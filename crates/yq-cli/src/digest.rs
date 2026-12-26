//! 会话归档的**语义**摘要：让模型把这一场聊了什么，用一段像人记得的话写下来。
//!
//! 确定性摘要（`build_session_summary`）是**抽取式**的：它把首、中、末几条消息
//! 裁一段拼起来，读得出「聊过什么」，却答不了「所以呢」。这里补的是后者。
//!
//! ## 为什么是脱离终端的子进程
//!
//! 会话收尾（退出 / EOF / `/new`）不能被模型拖住：断网、慢网关、额度耗尽都
//! 不该让用户按 `Ctrl-D` 之后卡在终端里。所以父进程照旧**当场**写确定性摘要，
//! 然后 spawn 一个 `session-digest` 子进程（对话稿从 stdin 递过去），立刻返回。
//!
//! 子进程改写的是**同一行**：单条 `UPDATE`，条件带上读到的那份正文，不新插行、
//! 不碰别的会话。任何一步失败（模型不可达、行被删、正文已变）都安静退出——
//! 确定性摘要仍在，归档最坏也只是回到旧行为，不会变成空白。
//!
//! ## 模型不许碰的东西
//!
//! 归档最前面的 `未收尾：…`（本会话清单里没做完的条目）由代码**逐字保留**，
//! 不进提示词、不交给模型改写：它是机器事实，不是叙述。

use std::io::Read;
use std::process::{Command, Stdio};

use yq_core::message::{Message, Role};
use yq_llm::types::{ChatMessage, ChatRequest};

/// 交给模型的对话稿上限（字符）。
///
/// 太短会丢掉中段的转折，太长只是把尾延迟拉长；12k 字符够放下几十轮对话的骨架。
pub const TRANSCRIPT_MAX_CHARS: usize = 12_000;

/// 单条消息进对话稿的上限：一条长粘贴不该吃掉整份预算。
pub const TRANSCRIPT_LINE_MAX_CHARS: usize = 240;

/// 语义正文上限：与开场线索只读归档前 400 字符同一口径。
pub const DIGEST_MAX_CHARS: usize = 360;

/// 归档正文总上限（`未收尾` 前缀 + 语义正文）。
pub const ARCHIVE_MAX_CHARS: usize = 420;

/// 系统提示：只描述任务与边界，不含任何用户数据。
const DIGEST_SYSTEM_PROMPT: &str = "\
你是会话归档的整理者。读下面这段对话，把它写成一段简短的第三人称记录，\
让隔一天回来的本人一眼看出「上次聊到哪儿、结论是什么、下一步要做什么」。

要求：
- 只写 1 到 3 句，不超过 220 个字；
- 只依据对话里出现过的内容，不补充、不推测、不评价，不编造数字与结论；
- 不复述寒暄，不分点、不加标题、不加「总结：」这类前缀；
- 如果对话没有实质内容，就写「这一场没有实质话题」，不要硬凑。";

/// 把会话历史压成交给模型的对话稿。
///
/// 丢掉工具结果与 `[TOOL_TRACE]`（那是过程，不是话题），用户与助手各一行。
/// 装不下时保开头与**最近**若干条，中间插一行省略标记——开头定话题，
/// 结尾定结论，中间的细节留给确定性摘要。
pub fn transcript_for_digest(history: &[Message], max_chars: usize) -> Option<String> {
    if history.is_empty() || max_chars < 64 {
        return None;
    }
    let lines: Vec<String> = history
        .iter()
        .filter_map(|m| {
            let role = match m.role {
                Role::User => "用户",
                Role::Assistant => "助手",
                _ => return None,
            };
            let body = m.content.split("[TOOL_TRACE]").next().unwrap_or("").trim();
            if body.is_empty() {
                return None;
            }
            // 工具结果不只以 Role::Tool 出现：文本协议把它作为 user 消息回传，
            // 原生协议下它也可能以「工具结果：[TOOL_RESULT …]」留在 assistant 消息里。
            // 两种都是过程输出（可能含文件内容、环境变量），不进交给模型的对话稿。
            let probe = body.strip_prefix("工具结果：").unwrap_or(body).trim_start();
            if probe.starts_with("[TOOL_RESULT") {
                return None;
            }
            let flat = body.replace('\n', " ");
            let mut line = format!("{role}：{flat}");
            if line.chars().count() > TRANSCRIPT_LINE_MAX_CHARS {
                let mut clipped: String = line.chars().take(TRANSCRIPT_LINE_MAX_CHARS).collect();
                clipped.push('…');
                line = clipped;
            }
            Some(line)
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let sizes: Vec<usize> = lines.iter().map(|l| l.chars().count() + 1).collect();
    let total: usize = sizes.iter().sum();
    if total <= max_chars {
        let mut out = lines.join("\n");
        out.push('\n');
        return Some(out);
    }
    // 超预算：必留第一条，再从最后一条往前装，直到装不下为止。
    let mut keep = vec![0usize];
    let mut used = sizes[0];
    for idx in (1..lines.len()).rev() {
        if used + sizes[idx] > max_chars {
            break;
        }
        used += sizes[idx];
        keep.push(idx);
    }
    keep.sort_unstable();
    let mut out = String::new();
    let mut prev: Option<usize> = None;
    for &idx in &keep {
        if let Some(p) = prev {
            let gap = idx - p - 1;
            if gap > 0 {
                out.push_str(&format!("（中间省略 {gap} 条）\n"));
            }
        }
        out.push_str(&lines[idx]);
        out.push('\n');
        prev = Some(idx);
    }
    Some(out)
}

/// 清洗模型输出：去掉前缀、引号与换行，压成一段，按上限裁剪。
///
/// 模型常见的手滑有两种：开头加一句「好的，以下是摘要：」，或者自带
/// 「语义归档：」这类前缀。前者按「正文标记出现在前 40 个字符内就整段切掉」处理，
/// 后者同理；剥完是空的就当这次改写失败（返回 `None`，归档保持确定版）。
pub fn clean_digest(raw: &str) -> Option<String> {
    let mut text = raw.replace(['\r', '\n'], " ");
    for marker in [
        "语义归档（自动生成）：",
        "语义归档（自动生成）:",
        "语义归档：",
        "语义归档:",
        "会话归档：",
        "会话归档:",
        "归档：",
        "摘要：",
        "摘要:",
    ] {
        if let Some(pos) = text.find(marker) {
            if text[..pos].chars().count() <= 40 {
                text = text[pos + marker.len()..].to_string();
            }
            break;
        }
    }
    let text = text
        .trim()
        .trim_matches(|c| c == '"' || c == '\u{201c}' || c == '\u{201d}');
    // 压缩连续空白（模型偶尔用两个空格排版）。
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut out: String = collapsed.chars().take(DIGEST_MAX_CHARS).collect();
    if collapsed.chars().count() > DIGEST_MAX_CHARS {
        out.push('…');
    }
    Some(out)
}

/// 组装归档正文：`未收尾` 在前（开场线索只读前 400 字符），语义正文在后。
pub fn compose_archive(unfinished: Option<&str>, semantic: &str) -> String {
    let semantic = semantic.trim();
    let labeled = format!("语义归档（自动生成）：{semantic}");
    let joined = match unfinished {
        Some(prefix) if !prefix.trim().is_empty() => format!("{} {}", prefix.trim(), labeled),
        _ => labeled,
    };
    let mut out: String = joined.chars().take(ARCHIVE_MAX_CHARS).collect();
    if joined.chars().count() > ARCHIVE_MAX_CHARS {
        out.push('…');
    }
    out
}

/// 提示词：`(system, user)`。用户数据只进 user 消息。
pub fn digest_prompt(transcript: &str) -> (String, String) {
    (
        DIGEST_SYSTEM_PROMPT.to_string(),
        format!("对话如下：\n\n{transcript}"),
    )
}

/// 子进程要用的开关：一个会话归档行的定位信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestJob {
    /// `memories.id`
    pub row: i64,
    /// `memories.scope`，形如 `repl:<uuid>` / `tui:<uuid>` / `api:<uuid>`。
    pub scope: String,
    /// 这一行的「未收尾」前缀，由父进程逐字给出（`None` 表示本场没有未收尾条目）。
    ///
    /// 为什么由父进程传而不是从行里再拆出来：前缀本身含空格与括号，
    /// 事后再拆一定会拆错；父进程手上就有原文，传过来最省事也最准确。
    pub unfinished: Option<String>,
}

/// 在父进程里拉起 `session-digest` 子进程（不等待、不阻塞退出）。
///
/// 任何一个环节失败（拿不到自身路径、spawn 被拒、写 stdin 失败）都只记一条
/// debug 日志：确定性摘要已经落库，语义改写是**加分项**，不该反过来弄坏收尾。
pub fn spawn_digest(scope: &str, row: i64, unfinished: Option<&str>, transcript: &str) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("语义归档跳过（拿不到自身路径）: {}", e);
            return;
        }
    };
    let mut cmd = Command::new(exe);
    cmd.arg("session-digest")
        .arg("--row")
        .arg(row.to_string())
        .arg("--scope")
        .arg(scope)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(prefix) = unfinished {
        cmd.arg("--unfinished").arg(prefix);
    }
    // 父进程退出（终端关闭、Ctrl-D）不该把子进程一起带走：
    // 新进程组，父进程的 SIGHUP / SIGHUP 类信号到不了它。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("语义归档跳过（拉起子进程失败）: {}", e);
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        if let Err(e) = stdin.write_all(transcript.as_bytes()) {
            tracing::debug!("语义归档跳过（写对话稿失败）: {}", e);
        }
        // 关掉 stdin 让子进程读到 EOF；不 wait，父进程立刻走人。
    }
    tracing::debug!("已拉起语义归档子进程 row={} scope={}", row, scope);
    // 不阻塞父进程，但要把子进程收尸：REPL / TUI 是长驻进程，`/new` 每归档一次
    // 就 spawn 一个子进程，`Child` 被丢弃并不会 wait，结束的子进程会一直以僵尸
    // 形态占着进程表，直到父进程退出。放到后台线程里 wait，既不等待也不留僵尸。
    if let Err(e) = std::thread::Builder::new()
        .name("session-digest-reaper".into())
        .spawn(move || {
            let mut child = child;
            let _ = child.wait();
        })
    {
        tracing::debug!("语义归档子进程回收线程启动失败: {}", e);
    }
}

/// 子进程入口：读 stdin 的对话稿 → 调模型 → **原地**改写那一行归档。
///
/// 返回 `Result<(), String>`：出问题只写在日志里，调用方照常以 0 退出，
/// 不让一次失败的加分项变成一条可见的错误。
pub async fn rewrite_archive_row(
    pool: &sqlx::PgPool,
    llm: &yq_llm::LlmConfig,
    job: &DigestJob,
    transcript: &str,
) -> Result<(), String> {
    let source = yq_memory::source::Source::capture(pool, &job.scope)
        .await
        .map_err(|e| e.to_string())?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT content FROM memories \
         WHERE id = $1 AND scope = $2 AND kind = 'session_summary' \
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(job.row)
    .bind(&job.scope)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("读取归档行失败: {e}"))?;
    let current = current.ok_or_else(|| "归档行不存在（可能已被清理）".to_string())?;
    // 父进程写下归档之后、子进程读到它之前，操作员可能已经用 `mem correct`
    // 更正过这一行（更正会把 verification 置为 confirmed）。此时读到的「当前正文」
    // 已经是更正后的内容，下面按正文比对的 UPDATE 拦不住它，会用模型摘要盖掉
    // 操作员的更正，却保留 confirmed 标记。所以已确认的行一律不改写。
    let confirmed: bool = sqlx::query_scalar(
        "SELECT COALESCE(meta->>'verification' = 'confirmed', false) FROM memories \
         WHERE id = $1 AND scope = $2 AND kind = 'session_summary'",
    )
    .bind(job.row)
    .bind(&job.scope)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("读取归档确认状态失败: {e}"))?
    .unwrap_or(false);
    if confirmed {
        return Err("归档已被操作员确认或更正，不做语义改写".to_string());
    }
    // 历史太短（聊了一两句）不值得为它调一次模型。
    if transcript.lines().count() < 6 {
        return Err("对话太短，跳过语义改写".to_string());
    }
    let (system, user) = digest_prompt(transcript);
    let request = ChatRequest {
        model: llm.model.clone(),
        messages: vec![ChatMessage::system(&system), ChatMessage::user(&user)],
        temperature: Some(0.2),
        max_tokens: Some(400),
        stream: None,
        stream_options: None,
        tools: Vec::new(),
        tool_choice: None,
    };
    let client =
        yq_llm::LlmClient::new(llm.clone()).map_err(|e| format!("构造 LLM 客户端失败: {e}"))?;
    let response = client
        .complete(request)
        .await
        .map_err(|e| format!("调用模型失败: {e}"))?;
    let raw = response.first_text().unwrap_or_default();
    let semantic = clean_digest(&raw).ok_or_else(|| "模型输出为空".to_string())?;
    let archive = compose_archive(job.unfinished.as_deref(), &semantic);
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    source
        .bind(&mut tx)
        .await
        .map_err(|_| "归档来源已变化，已放弃迟到改写".to_string())?;
    let updated = sqlx::query(
        "UPDATE memories SET content = $1, embedding = NULL, updated_at = now() \
         WHERE id = $2 AND scope = $3 AND kind = 'session_summary' AND content = $4 \
           AND COALESCE(meta->>'verification', '') <> 'confirmed'",
    )
    .bind(&archive)
    .bind(job.row)
    .bind(&job.scope)
    .bind(&current)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("改写归档行失败: {e}"))?
    .rows_affected();
    tx.commit().await.map_err(|e| e.to_string())?;
    if updated == 0 {
        return Err("归档行在改写期间被改过，放弃覆盖".to_string());
    }
    Ok(())
}

/// 找出这一场会话已经写过的、对应同一份确定性归档的行。
///
/// `Memories::remember` 按 scope + kind + 正文精确去重，但语义改写会把正文换掉，
/// 于是用 `--session` / `--continue` 重开同一场、不发消息就退出时，确定性归档
/// 找不到原来那一行，会再插一行、再调一次模型。父进程写归档时把确定性正文
/// 原样记在 `meta.archive_source`，这里据此找回原来那一行。
pub async fn find_existing_archive(
    pool: &sqlx::PgPool,
    db_scope: &str,
    archive: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM memories \
         WHERE scope = $1 AND kind = 'session_summary' \
           AND (content = $2 OR meta->>'archive_source' = $2) \
           AND (expires_at IS NULL OR expires_at > now()) \
         ORDER BY id LIMIT 1",
    )
    .bind(db_scope)
    .bind(archive)
    .fetch_optional(pool)
    .await
}

/// 把父进程写下的确定性归档正文记到 `meta.archive_source`，作为去重键。
/// 只在该键还不存在时写，避免覆盖先前记下的来源。
pub async fn record_archive_source(
    pool: &sqlx::PgPool,
    row: i64,
    db_scope: &str,
    archive: &str,
) -> Result<(), sqlx::Error> {
    let source = yq_memory::source::Source::capture(pool, db_scope).await?;
    let mut tx = pool.begin().await?;
    source.bind(&mut tx).await?;
    sqlx::query(
        "UPDATE memories SET meta = COALESCE(meta, '{}'::jsonb) \
             || jsonb_build_object('archive_source', $3::text) \
         WHERE id = $1 AND scope = $2 AND kind = 'session_summary' \
           AND content=$3 AND meta->>'archive_source' IS NULL",
    )
    .bind(row)
    .bind(db_scope)
    .bind(archive)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// 从 stdin 读对话稿（子进程只有这一种输入方式）。
pub fn read_transcript_from_stdin() -> std::io::Result<String> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, text: &str) -> Message {
        Message {
            role,
            content: text.to_string(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_result: None,
        }
    }

    #[test]
    fn transcript_drops_tool_trace_and_tool_results() {
        let history = vec![
            msg(Role::User, "帮我看下 CI"),
            msg(Role::Assistant, "好[TOOL_TRACE]\n{\"tool\":\"bash\"}"),
            msg(Role::Tool, "route table"),
            msg(Role::Assistant, "   "),
        ];
        let out = transcript_for_digest(&history, 500).expect("有用户与助手消息就该产出对话稿");
        assert_eq!(out, "用户：帮我看下 CI\n助手：好\n");
    }

    #[test]
    fn transcript_drops_tool_results_carried_as_text() {
        let history = vec![
            msg(Role::User, "看下主机名"),
            msg(
                Role::User,
                "[TOOL_RESULT tool=bash ok=true]\nstdout: host-a\n[/TOOL_RESULT]",
            ),
            msg(
                Role::Assistant,
                "工具结果：[TOOL_RESULT tool=bash ok=true] stdout: host-a [/TOOL_RESULT]",
            ),
            msg(Role::Assistant, "主机名是 host-a"),
        ];
        let out = transcript_for_digest(&history, 500).expect("有对话就该产出对话稿");
        assert_eq!(out, "用户：看下主机名\n助手：主机名是 host-a\n");
    }

    #[test]
    fn transcript_keeps_head_and_tail_when_over_budget() {
        let mut history = vec![msg(Role::User, "开场问题：wasmtime 怎么升")];
        for i in 0..40 {
            history.push(msg(
                Role::Assistant,
                &format!("第{i}条很长的中间过程{}", "细".repeat(60)),
            ));
        }
        history.push(msg(Role::User, "结论呢"));
        let out = transcript_for_digest(&history, 600).expect("应产出对话稿");
        assert!(out.contains("开场问题"), "开头要保住：{out}");
        assert!(out.contains("结论呢"), "最近一条要保住：{out}");
        assert!(out.contains("中间省略"), "掐掉中段要留标记：{out}");
        assert!(
            out.chars().count() <= 700,
            "总长要受控：{}",
            out.chars().count()
        );
        assert!(!out.contains("第20条"), "中段不该混进来：{out}");
    }

    #[test]
    fn transcript_is_none_for_empty_or_tiny_budget() {
        assert!(transcript_for_digest(&[], 500).is_none());
        let history = vec![msg(Role::User, "在吗")];
        assert!(transcript_for_digest(&history, 10).is_none());
    }

    #[test]
    fn clean_digest_strips_preamble_quotes_and_newlines() {
        let raw = "好的，以下是摘要：\n语义归档：\n“用户想让提醒在手机上真的响，\n已把 Telegram 出口接上。”";
        let out = clean_digest(raw).expect("剥完仍有内容");
        assert_eq!(out, "用户想让提醒在手机上真的响， 已把 Telegram 出口接上。");
    }

    #[test]
    fn clean_digest_rejects_empty_and_caps_length() {
        assert!(clean_digest("   \n  ").is_none());
        assert!(clean_digest("语义归档：").is_none());
        let long = "字".repeat(DIGEST_MAX_CHARS + 50);
        let out = clean_digest(&long).unwrap();
        assert_eq!(out.chars().count(), DIGEST_MAX_CHARS + 1);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn compose_archive_puts_unfinished_first_and_caps_total() {
        let out = compose_archive(
            Some("未收尾：升 wasmtime"),
            "聊了升级路径，决定先跑全仓测试。",
        );
        assert!(out.starts_with("未收尾：升 wasmtime "), "{out}");
        assert!(out.contains("语义归档（自动生成）：聊了升级路径"), "{out}");
        assert!(out.ends_with("决定先跑全仓测试。"), "{out}");
        let long = "字".repeat(ARCHIVE_MAX_CHARS + 20);
        let out = compose_archive(None, &long);
        assert_eq!(out.chars().count(), ARCHIVE_MAX_CHARS + 1);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn digest_prompt_keeps_user_data_out_of_system_role() {
        let (system, user) = digest_prompt("用户：机密内容\n");
        assert!(!system.contains("机密内容"));
        assert!(user.contains("机密内容"));
        assert!(system.contains("不编造") || system.contains("不补充"));
    }

    #[test]
    fn job_is_comparable_for_the_child_handoff() {
        let a = DigestJob {
            row: 7,
            scope: "repl:x".into(),
            unfinished: Some("未收尾：修 wasmtime".into()),
        };
        let b = a.clone();
        assert_eq!(a, b);
    }
}
