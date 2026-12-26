// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 响应格式化 —— `[心跳]` 前缀、≤200 字分片（SPEC 第九 / 十五节）。
//!
//! QQ 风控约束：
//!   · 单条消息不超过 200 字
//!   · 超长自动分片
//!   · 心跳消息加 `[心跳]` 前缀区分
//!   · 不用特殊字符堆砌，不刷屏

/// QQ 单条消息最大字符数（**OneBot11 / NapCat 路径**）。
///
/// 这是给第三方客户端路径的保守值（NapCat 风控较严）。
pub const QQ_MAX_MESSAGE_CHARS: usize = 200;

/// QQ **官方开放平台** 单条消息的字符上限。
///
/// 官方限制为 **2000 字**（远宽于 NapCat 路径的 200）。
/// 用这个值可让正常长度的回复一条发完，避免无谓的分片。
pub const QQ_OFFICIAL_MAX_CHARS: usize = 2000;

/// 心跳消息前缀（与 yq-heartbeat 保持一致）。
pub const HEARTBEAT_PREFIX: &str = "[心跳] ";

/// 分片标记（续条时附加）。
pub const CONTINUATION_MARK: &str = "（续）";

/// Markdown 富文本续条前缀：独占一段并留空行，防止破坏后续标题/列表/代码块语法。
pub const MARKDOWN_CONTINUATION_PREFIX: &str = "（续）\n\n";

/// QQ 官方消息准备结果：分片内容 + 是否按 Markdown（`msg_type = 2`）直发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedOfficialMessage {
    /// 分片后的消息正文列表（每片 ≤ `max_chars`）
    pub chunks: Vec<String>,
    /// `true` 表示以 QQ 官方 API v2 `msg_type=2` 直发 Markdown；`false` 表示走纯文本路径
    pub is_markdown: bool,
}

/// 把长文本按 ≤`max_chars` 分片。
///
/// 优先在**换行**处切分，其次在**句末标点**，最后硬切 —— 可读性更好。
pub fn split_for_qq(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return vec![text.to_string()];
    }

    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return vec![text.to_string()];
    }

    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    // 按行处理，行内超长再按句末标点切
    for line in text.split_inclusive('\n') {
        for piece in split_line_for_qq(line, max_chars) {
            let piece_len = piece.chars().count();
            if current_len + piece_len > max_chars && !current.is_empty() {
                out.push(std::mem::take(&mut current));
                current_len = 0;
            }
            current.push_str(&piece);
            current_len += piece_len;
        }
    }

    if !current.is_empty() {
        out.push(current);
    }

    if out.is_empty() {
        out.push(text.to_string());
    }
    out
}

/// 单行切分：优先在句末标点处断开。
fn split_line_for_qq(line: &str, max_chars: usize) -> Vec<String> {
    if line.chars().count() <= max_chars {
        return vec![line.to_string()];
    }

    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for ch in line.chars() {
        current.push(ch);
        current_len += 1;

        let is_break = matches!(ch, '。' | '！' | '？' | '；' | '\n' | '.' | '!' | '?');
        if current_len >= max_chars || (is_break && current_len >= max_chars / 2) {
            out.push(std::mem::take(&mut current));
            current_len = 0;
        }
    }

    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// 去掉投递层混进正文的噪声（用户可见文本的最终关口）。
///
/// 两类真实故障：
/// 1. **开头孤立的 `null`** —— 上游把 JSON `null` 当文本拼进了正文，
///    客户端会显示成「null现在开始校验…」。只吃掉开头那一个 token，
///    且后面必须紧跟空白/标点/换行，避免误伤 `nullable` 这类正常词。
/// 2. **客户端占位串** —— 引用、合并转发等无法解析的元素，客户端会把它
///    当正文发回来（`不支持此类型消息` / `不支持的元素类型`）。整行剔除。
pub fn strip_delivery_artifacts(text: &str) -> String {
    let mut s = text.trim_start();
    loop {
        let head: String = s.chars().take(4).collect::<String>().to_ascii_lowercase();
        if head != "null" {
            break;
        }
        let rest = &s[4..];
        match rest.chars().next() {
            Some(c) if c.is_ascii_alphanumeric() => break,
            _ => {
                s = rest.trim_start_matches(['\n', '\r', ' ', '\t', '：', ':', ',', '，']);
            }
        }
    }
    let kept: Vec<&str> = s
        .lines()
        .filter(|line| {
            !matches!(
                line.trim(),
                "不支持此类型消息" | "不支持的元素类型" | "不支持的消息类型"
            )
        })
        .collect();
    kept.join("\n")
}

/// 格式化一次普通回复（分片 + 续条标记）。
pub fn format_reply(text: &str) -> Vec<String> {
    let cleaned = strip_delivery_artifacts(text);
    let parts = split_for_qq(&cleaned, QQ_MAX_MESSAGE_CHARS);
    mark_continuation(parts)
}

/// 格式化回复（指定单条上限）。
///
/// 官方开放平台路径应传 [`QQ_OFFICIAL_MAX_CHARS`]（900），
/// 避免正常长度的回复被无谓切分。
pub fn format_reply_with_limit(text: &str, max_chars: usize) -> Vec<String> {
    let cleaned = strip_delivery_artifacts(text);
    let parts = split_for_qq(&cleaned, max_chars);
    mark_continuation(parts)
}

/// 格式化心跳消息：加 `[心跳]` 前缀后分片。
pub fn format_heartbeat_message(text: &str) -> Vec<String> {
    let body = text.strip_prefix(HEARTBEAT_PREFIX).unwrap_or(text);
    let full = format!("{}{}", HEARTBEAT_PREFIX, body);
    let parts = split_for_qq(&full, QQ_MAX_MESSAGE_CHARS);
    mark_continuation(parts)
}

/// 给多片消息加续条标记（仅当多于一片时）。
fn mark_continuation(parts: Vec<String>) -> Vec<String> {
    let n = parts.len();
    if n <= 1 {
        return parts;
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            if i == 0 {
                p
            } else {
                format!("{}{}", CONTINUATION_MARK, p)
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
struct MarkdownBlock {
    text: String,
    is_fenced: bool,
}

/// 将 Markdown 解析为顶层原子块（以空行分段；围栏代码块即使内部含空行也视作单个原子块）。
fn parse_markdown_blocks(input: &str) -> Vec<MarkdownBlock> {
    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;

    for line in input.lines() {
        if let Some((f_char, f_len)) = open_fence {
            current_lines.push(line);
            if crate::markdown::is_closing_fence(line, f_char, f_len) {
                blocks.push(MarkdownBlock {
                    text: current_lines.join("\n"),
                    is_fenced: true,
                });
                current_lines.clear();
                open_fence = None;
            }
            continue;
        }

        if let Some(fence) = crate::markdown::parse_opening_fence(line) {
            if !current_lines.is_empty() {
                blocks.push(MarkdownBlock {
                    text: current_lines.join("\n"),
                    is_fenced: false,
                });
                current_lines.clear();
            }
            open_fence = Some(fence);
            current_lines.push(line);
            continue;
        }

        if line.trim().is_empty() {
            if !current_lines.is_empty() {
                blocks.push(MarkdownBlock {
                    text: current_lines.join("\n"),
                    is_fenced: false,
                });
                current_lines.clear();
            }
            continue;
        }

        current_lines.push(line);
    }

    if !current_lines.is_empty() {
        blocks.push(MarkdownBlock {
            text: current_lines.join("\n"),
            is_fenced: open_fence.is_some(),
        });
    }

    blocks
}

/// 检查单行内联 Markdown 标记是否自洽（避免按行切分时切断跨行未闭合语法）。
fn is_line_inline_balanced(line: &str) -> bool {
    // 反引号成对
    if line.chars().filter(|&c| c == '`').count() % 2 != 0 {
        return false;
    }
    // `**` 成对
    if line.matches("**").count() % 2 != 0 {
        return false;
    }
    // `~~` 成对
    if line.matches("~~").count() % 2 != 0 {
        return false;
    }
    // `[` 与 `]` 数量配平，避免把跨行链接从中腰斩
    let open_brackets = line.chars().filter(|&c| c == '[').count();
    let close_brackets = line.chars().filter(|&c| c == ']').count();
    open_brackets == close_brackets
}

/// 语法安全的 Markdown 分片（用于 QQ 官方 API v2 `msg_type = 2`）。
///
/// 策略：
/// 1. 整体 ≤ `max_chars` 时原样单片返回；
/// 2. 否则按空行段落切分，并将围栏代码块（`` ``` `` / `~~~`）视为不可拆分的原子块；
/// 3. 非代码块的多行段若单片超限，仅当逐行均 ≤ 预算且每行内联标记自洽时按行边界切分；
/// 4. 若仍存在无法安全切分的超限原子块（如超长围栏代码块或超长单行富文本），返回 `None`，
///    由调用方整体降级为纯文本分片发送，杜绝截断 Markdown 语法造成乱码；
/// 5. 多片时在续片顶部追加 `（续）\n\n`（独立段落，保证不破坏后续标题/列表/代码块语法），
///    并预先扣减预算确保最终每片严格 ≤ `max_chars`。
pub fn split_markdown_safe(input: &str, max_chars: usize) -> Option<Vec<String>> {
    if max_chars == 0 || input.chars().count() <= max_chars {
        return Some(vec![input.to_string()]);
    }

    let cont_len = MARKDOWN_CONTINUATION_PREFIX.chars().count();
    if max_chars <= cont_len {
        return None;
    }

    let blocks = parse_markdown_blocks(input);
    if blocks.is_empty() {
        return Some(vec![input.to_string()]);
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    let budget_for = |chunk_idx: usize| -> usize {
        if chunk_idx == 0 {
            max_chars
        } else {
            max_chars - cont_len
        }
    };

    for block in blocks {
        let block_len = block.text.chars().count();
        let cur_budget = budget_for(chunks.len());

        // 当前块能直接放入当前片
        if current.is_empty() && block_len <= cur_budget {
            current = block.text;
            current_len = block_len;
            continue;
        }
        if !current.is_empty() && current_len + 2 + block_len <= cur_budget {
            current.push_str("\n\n");
            current.push_str(&block.text);
            current_len += 2 + block_len;
            continue;
        }

        // 先收口当前片
        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }

        // 检查新片预算能否容纳整块
        let next_budget = budget_for(chunks.len());
        if block_len <= next_budget {
            current = block.text;
            current_len = block_len;
            continue;
        }

        // 单块超限：围栏代码块绝不腰斩，整体降级
        if block.is_fenced {
            return None;
        }

        // 非围栏多行块：仅在每行均不超限且内联语法自洽时按行切分
        let lines: Vec<&str> = block.text.lines().collect();
        if lines.len() <= 1 {
            return None;
        }
        let min_future_budget = max_chars - cont_len;
        if !lines
            .iter()
            .all(|l| l.chars().count() <= min_future_budget && is_line_inline_balanced(l))
        {
            return None;
        }

        for line in lines {
            let line_len = line.chars().count();
            let b = budget_for(chunks.len());
            if current.is_empty() {
                if line_len > b {
                    return None;
                }
                current.push_str(line);
                current_len = line_len;
            } else if current_len + 1 + line_len <= b {
                current.push('\n');
                current.push_str(line);
                current_len += 1 + line_len;
            } else {
                chunks.push(std::mem::take(&mut current));
                let nb = budget_for(chunks.len());
                if line_len > nb {
                    return None;
                }
                current.push_str(line);
                current_len = line_len;
            }
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    if chunks.len() > 1 {
        for chunk in chunks.iter_mut().skip(1) {
            *chunk = format!("{MARKDOWN_CONTINUATION_PREFIX}{chunk}");
        }
    }

    Some(chunks)
}

/// 为 QQ 官方渠道准备出站消息（统一收敛富文本开关、表格适配、语法安全分片与纯文本兜底）。
///
/// - `markdown_enabled == false`：完全走旧的纯文本降级路径（`markdown_to_plain` + `format_reply_with_limit`）；
/// - `markdown_enabled == true`：
///   1. 先做最小表格适配（`adapt_markdown_for_qq`，仅转代码块外 GFM 表格）；
///   2. 若正文不含富文本语法（例如纯文本回复或 `✦ ◆ ◇ ·` 系统消息），直接纯文本分片发送；
///   3. 若含富文本语法，执行 [`split_markdown_safe`]：成功则以 `is_markdown = true`（`msg_type = 2`）直发；
///      若存在无法安全切分的超限原子块，则整体降级为纯文本分片（`is_markdown = false`）。
pub fn prepare_official_message(
    text: &str,
    max_chars: usize,
    markdown_enabled: bool,
) -> PreparedOfficialMessage {
    if !markdown_enabled {
        let plain = crate::markdown::markdown_to_plain(text);
        return PreparedOfficialMessage {
            chunks: format_reply_with_limit(&plain, max_chars),
            is_markdown: false,
        };
    }

    let adapted = crate::markdown::adapt_markdown_for_qq(text);
    if !crate::markdown::needs_markdown(&adapted) {
        return PreparedOfficialMessage {
            chunks: format_reply_with_limit(&adapted, max_chars),
            is_markdown: false,
        };
    }

    match split_markdown_safe(&adapted, max_chars) {
        Some(chunks) => PreparedOfficialMessage {
            chunks,
            is_markdown: true,
        },
        None => {
            tracing::debug!(
                "Markdown 含超限原子块（上限 {max_chars} 字符），整体降级为纯文本分片发送"
            );
            let plain = crate::markdown::markdown_to_plain(text);
            PreparedOfficialMessage {
                chunks: format_reply_with_limit(&plain, max_chars),
                is_markdown: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_single_chunk() {
        let parts = split_for_qq("你好", 200);
        assert_eq!(parts, vec!["你好".to_string()]);
    }

    #[test]
    fn long_text_is_split_and_each_piece_within_limit() {
        let text = "这是一句话。".repeat(80); // 约 480 字
        let parts = split_for_qq(&text, 200);
        assert!(parts.len() > 1, "应被分片");
        for p in &parts {
            assert!(
                p.chars().count() <= 200,
                "分片超长: {} 字",
                p.chars().count()
            );
        }
        // 分片内容拼回去应与原文一致（忽略可能的换行边界差异）
        let joined: String = parts.concat();
        assert_eq!(joined.chars().count(), text.chars().count());
    }

    #[test]
    fn heartbeat_prefix_is_added_once() {
        let parts = format_heartbeat_message("该浇花了");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].starts_with(HEARTBEAT_PREFIX));
        assert_eq!(parts[0], "[心跳] 该浇花了");
    }

    #[test]
    fn heartbeat_prefix_not_duplicated() {
        let parts = format_heartbeat_message("[心跳] 该浇花了");
        assert_eq!(parts[0], "[心跳] 该浇花了");
    }

    #[test]
    fn continuation_mark_added_on_extra_parts() {
        let text = "甲".repeat(500);
        let parts = format_reply(&text);
        assert!(parts.len() > 1);
        assert!(!parts[0].starts_with(CONTINUATION_MARK));
        assert!(parts[1].starts_with(CONTINUATION_MARK));
    }

    #[test]
    fn cjk_measured_in_chars_not_bytes() {
        // 200 个汉字 = 600 字节，但只算 200 字符 → 不应分片
        let text = "汉".repeat(200);
        let parts = split_for_qq(&text, 200);
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn split_markdown_safe_splits_at_blank_lines_and_preserves_syntax() {
        let p1 = format!("## 第一节\n**重点**：{}", "甲".repeat(40));
        let p2 = "```rust\nfn demo() {\n\n    println!(\"ok\");\n}\n```";
        let p3 = format!("## 第三节\n- {}", "乙".repeat(40));
        let doc = format!("{p1}\n\n{p2}\n\n{p3}");

        let parts = split_markdown_safe(&doc, 90).expect("多段文档应能按空行安全分片");
        assert!(parts.len() >= 2, "应切分为多片: {parts:?}");
        for (idx, chunk) in parts.iter().enumerate() {
            assert!(
                chunk.chars().count() <= 90,
                "第 {idx} 片超限（{} > 90）:\n{chunk}",
                chunk.chars().count()
            );
            // 代码围栏必须成对闭合，不得被截断
            let fences = chunk.matches("```").count();
            assert_eq!(fences % 2, 0, "第 {idx} 片代码块围栏未闭合:\n{chunk}");
            // 续片前缀必须独立成段，不能粘连到 ## 标题前破坏语法
            if idx > 0 {
                assert!(
                    chunk.starts_with(MARKDOWN_CONTINUATION_PREFIX),
                    "续片应带独立段落续条前缀:\n{chunk}"
                );
            }
        }
        // 围栏代码块内容完整留在同一片中（包含内部空行）
        assert!(
            parts
                .iter()
                .any(|p| p.contains("fn demo()") && p.contains("println!(\"ok\")")),
            "围栏代码块不得跨片拆分: {parts:?}"
        );
    }

    #[test]
    fn split_markdown_safe_returns_none_on_oversized_fenced_code_block() {
        let big_code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(30));
        assert!(
            split_markdown_safe(&big_code, 80).is_none(),
            "超限围栏代码块不得腰斩，应返回 None 触发降级"
        );
    }

    #[test]
    fn prepare_official_message_respects_markdown_switch_and_table_adaptation() {
        let md = "**结论**\n\n| 模块 | 状态 |\n|---|---|\n| auth | 正常 |\n\n详见 [文档](https://bot.qq.com)";

        // 1) markdown = true：保留粗体与链接，仅适配表格，is_markdown = true
        let rich = prepare_official_message(md, QQ_OFFICIAL_MAX_CHARS, true);
        assert!(rich.is_markdown);
        assert_eq!(rich.chunks.len(), 1);
        assert!(rich.chunks[0].contains("**结论**"));
        assert!(rich.chunks[0].contains("[文档](https://bot.qq.com)"));
        assert!(!rich.chunks[0].contains('|'));
        assert!(rich.chunks[0].contains("· auth（状态：正常）"));

        // 2) markdown = false：完全走旧纯文本降级路径
        let plain = prepare_official_message(md, QQ_OFFICIAL_MAX_CHARS, false);
        assert!(!plain.is_markdown);
        assert_eq!(plain.chunks.len(), 1);
        assert!(!plain.chunks[0].contains("**"));
        assert!(plain.chunks[0].contains("文档 (https://bot.qq.com)"));
    }

    #[test]
    fn prepare_official_message_degrades_oversized_single_markdown_block_to_plain() {
        let single_huge = format!("**标题** {}", "字".repeat(120));
        let prepared = prepare_official_message(&single_huge, 60, true);
        assert!(
            !prepared.is_markdown,
            "单片超限且不可安全切分时必须整体降级为纯文本"
        );
        assert!(prepared.chunks.len() >= 2);
        for chunk in &prepared.chunks {
            assert!(!chunk.contains("**"), "降级纯文本不应残留粗体标记: {chunk}");
        }
    }

    #[test]
    fn strip_delivery_artifacts_drops_leading_null_and_client_placeholders() {
        // 现场原文：客户端把 JSON null 当正文显示
        assert_eq!(
            strip_delivery_artifacts("null现在验证是否真的能跑通"),
            "现在验证是否真的能跑通"
        );
        assert_eq!(strip_delivery_artifacts("null\n先全量校验"), "先全量校验");
        assert_eq!(strip_delivery_artifacts("null：好的"), "好的");
        // 正常词不能被误伤
        assert_eq!(
            strip_delivery_artifacts("nullable 字段要判空"),
            "nullable 字段要判空"
        );
        // 引用/转发等不支持元素留下的占位串
        assert_eq!(
            strip_delivery_artifacts("正文第一行\n不支持此类型消息"),
            "正文第一行"
        );
        assert_eq!(
            strip_delivery_artifacts("不支持的元素类型\n真正的问题"),
            "真正的问题"
        );
        // 空输入不 panic
        assert_eq!(strip_delivery_artifacts(""), "");
    }

    #[test]
    fn format_reply_strips_artifacts_before_splitting() {
        let parts = format_reply("null云栖，我在。");
        assert_eq!(parts, vec!["云栖，我在。".to_string()]);
        for part in format_reply("好的\n不支持此类型消息") {
            assert!(!part.contains("不支持"), "{part}");
        }
    }

    #[test]
    fn prepare_official_message_keeps_plain_sysmsg_as_plain() {
        let sysmsg = "✦ 会话已重置\n◆ 模型：LongCat-2.5\n◆ 提供方：localgw\n◇ 历史已清空，从这条消息重新开始";
        let prepared = prepare_official_message(sysmsg, QQ_OFFICIAL_MAX_CHARS, true);
        assert!(!prepared.is_markdown, "纯文本系统消息无需走 msg_type=2");
        assert_eq!(prepared.chunks, vec![sysmsg.to_string()]);
    }
}
