// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Markdown 处理 —— QQ 纯文本降级 & QQ 官方 API v2 富文本直发适配
//!
//! ## 两条路径
//!
//! 1. **QQ 官方机器人 API v2 富文本直发（默认）**：
//!    QQ 官方单聊/群聊均支持 `msg_type = 2` 原生 Markdown（标题、加粗、斜体、删除线、
//!    行内代码/代码块、链接、图片、有序/无序列表、引用、分割线），**仅不支持表格**。
//!    [`adapt_markdown_for_qq`] 保留全部原生 Markdown 语法，只在代码块外把 GFM 表格
//!    通过 `render_table` 适配为缩进列表；[`needs_markdown`] 判断正文是否包含富文本标记。
//!
//! 2. **纯文本降级路径（OneBot11 / `[qq_official].markdown = false` / 单片超限兜底）**：
//!    [`markdown_to_plain`] 把 Markdown 降级为人类可读纯文本（去粗体/标题标记、表格转缩进列表、
//!    列表统一为 `·`、链接降级为 `文字 (url)`）。

/// 面向 QQ 官方 API v2 富文本直发的最小适配：
/// **保留全部原生 Markdown 语法**，仅将代码块外的 GFM 表格通过 `render_table` 适配为缩进列表
/// （QQ 官方 Markdown 渲染不支持表格语法）。
pub fn adapt_markdown_for_qq(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0usize;
    let mut open_fence: Option<(char, usize)> = None;

    while i < lines.len() {
        let line = lines[i];

        if let Some((f_char, f_len)) = open_fence {
            out.push_str(line);
            out.push('\n');
            if is_closing_fence(line, f_char, f_len) {
                open_fence = None;
            }
            i += 1;
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            open_fence = Some(fence);
            out.push_str(line);
            out.push('\n');
            i += 1;
            continue;
        }

        // 代码块外：连续的表格行且含分隔行（`|---|---|`）时适配为缩进列表
        if is_table_line(line) {
            let start = i;
            let mut table: Vec<&str> = Vec::new();
            while i < lines.len() && is_table_line(lines[i]) {
                table.push(lines[i]);
                i += 1;
            }
            if table.len() >= 2 && table.iter().any(|l| is_table_separator(l)) {
                out.push_str(&render_table(&table));
                out.push('\n');
            } else {
                for raw in &lines[start..i] {
                    out.push_str(raw);
                    out.push('\n');
                }
            }
            continue;
        }

        out.push_str(line);
        out.push('\n');
        i += 1;
    }

    out.trim_end_matches('\n').to_string()
}

/// 判断一段文本是否包含需要 QQ 官方 `msg_type=2` 渲染的 Markdown 语法。
///
/// 覆盖 QQ 官方文档支持的全部富文本语法：标题、加粗、斜体、删除线、行内/围栏代码、
/// 链接/图片、有序/无序列表、引用、分割线。纯文本与结构化系统提示（`✦ ◆ ◇ · ─`）返回 `false`。
pub fn needs_markdown(input: &str) -> bool {
    for line in input.lines() {
        let trimmed_start = line.trim_start();
        let trimmed = trimmed_start.trim_end();

        // 围栏代码块
        if parse_opening_fence(line).is_some() {
            return true;
        }

        // 标题：`# 标题` .. `###### 标题`
        let hashes = trimmed_start.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed_start[hashes..];
            if rest.starts_with(' ') && !rest.trim().is_empty() {
                return true;
            }
        }

        // 引用：`> 内容`
        if let Some(rest) = trimmed_start.strip_prefix("> ") {
            if !rest.trim().is_empty() {
                return true;
            }
        }

        // 无序列表：`- ` / `* ` / `+ `
        if ["- ", "* ", "+ "].iter().any(|m| {
            trimmed_start
                .strip_prefix(m)
                .is_some_and(|r| !r.trim().is_empty())
        }) {
            return true;
        }

        // 有序列表：`1. 项目`
        if is_ordered_list_line(trimmed_start) {
            return true;
        }

        // 水平分割线：`---` / `***` / `___`
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-')
                || trimmed.chars().all(|c| c == '*')
                || trimmed.chars().all(|c| c == '_'))
        {
            return true;
        }

        // 行内语法：加粗、删除线、行内代码、链接/图片、斜体
        if has_paired_delimiter(line, "**")
            || has_paired_delimiter(line, "~~")
            || has_paired_delimiter(line, "`")
            || has_markdown_link(line)
            || has_paired_single_asterisk(line)
            || has_word_bounded_underscore(line)
        {
            return true;
        }
    }

    false
}

/// 解析围栏代码块起始行（至少 3 个 `` ` `` 或 `~`），返回 `(围栏字符, 长度)`。
pub(crate) fn parse_opening_fence(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let first = t.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = t.chars().take_while(|c| *c == first).count();
    if count >= 3 {
        // CommonMark: 反引号围栏的 info string 不能再包含反引号（避免误把行内 ```` ```a``` ```` 当围栏）
        if first == '`' && t[count..].contains('`') {
            return None;
        }
        Some((first, count))
    } else {
        None
    }
}

/// 判断是否为匹配的围栏代码块结束行。
pub(crate) fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let t = line.trim_start();
    let count = t.chars().take_while(|c| *c == fence_char).count();
    count >= fence_len && t[count..].trim().is_empty()
}

fn is_ordered_list_line(trimmed_start: &str) -> bool {
    let digits = trimmed_start
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if digits == 0 {
        return false;
    }
    trimmed_start[digits..]
        .strip_prefix(". ")
        .is_some_and(|r| !r.trim().is_empty())
}

fn has_paired_delimiter(s: &str, delim: &str) -> bool {
    let mut rest = s;
    while let Some(start) = rest.find(delim) {
        let after_start = &rest[start + delim.len()..];
        if let Some(end) = after_start.find(delim) {
            if !after_start[..end].trim().is_empty() {
                return true;
            }
            rest = &after_start[end + delim.len()..];
        } else {
            break;
        }
    }
    false
}

fn has_markdown_link(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            while j + 1 < chars.len() {
                if chars[j] == ']' && chars[j + 1] == '(' {
                    let mut k = j + 2;
                    while k < chars.len() {
                        if chars[k] == ')' {
                            if k > j + 2 {
                                return true;
                            }
                            break;
                        }
                        k += 1;
                    }
                    break;
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

fn has_paired_single_asterisk(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let mut open: Option<usize> = None;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '*' {
            // 跳过连续 `**`
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                while i < chars.len() && chars[i] == '*' {
                    i += 1;
                }
                continue;
            }
            match open {
                None => open = Some(i),
                Some(start) => {
                    if i > start + 1
                        && !chars[start + 1].is_whitespace()
                        && !chars[i - 1].is_whitespace()
                    {
                        return true;
                    }
                    open = None;
                }
            }
        }
        i += 1;
    }
    false
}

fn has_word_bounded_underscore(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '_' && is_word_boundary_before(&chars, i) {
            let is_double = i + 1 < chars.len() && chars[i + 1] == '_';
            let step = if is_double { 2 } else { 1 };
            let mut j = i + step;
            while j + step - 1 < chars.len() {
                let matched = if is_double {
                    chars[j] == '_' && chars[j + 1] == '_' && is_word_boundary_after(&chars, j + 1)
                } else {
                    chars[j] == '_' && is_word_boundary_after(&chars, j)
                };
                if matched && j > i + step {
                    return true;
                }
                if chars[j].is_whitespace() {
                    break;
                }
                j += 1;
            }
            i += step;
            continue;
        }
        i += 1;
    }
    false
}

/// 把 Markdown 文本转换为适合 QQ 纯文本消息的形式。
pub fn markdown_to_plain(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];

        // ── 表格：连续的 | 开头行，整体转换 ──
        if is_table_line(line) {
            let mut table: Vec<&str> = Vec::new();
            while i < lines.len() && is_table_line(lines[i]) {
                table.push(lines[i]);
                i += 1;
            }
            out.push_str(&render_table(&table));
            out.push('\n');
            continue;
        }

        // ── 普通行 ──
        out.push_str(&convert_inline(line));
        out.push('\n');
        i += 1;
    }

    // 去掉结尾多余空行。
    //
    // **注意**：这里**不能**再补回换行 —— 消息是发给 QQ 的，
    // 尾部换行会让每条消息凭空多一个空行（用户实测反馈）。
    // 行间的结构性换行在循环里已经保留了。
    out.trim_end_matches('\n').to_string()
}

/// 判断是否为表格行（以 `|` 开头且含至少两个 `|`）。
fn is_table_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.matches('|').count() >= 2
}

/// 判断是否为表格分隔行（`|---|---|`）。
fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('|') {
        return false;
    }
    t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) && t.contains('-')
}

/// 把表格渲染成缩进列表。
///
/// 形如：
/// ```text
/// · 模块：说明
/// · 模块2：说明2
/// ```
fn render_table(table: &[&str]) -> String {
    if table.is_empty() {
        return String::new();
    }

    // 拆单元格
    let rows: Vec<Vec<String>> = table
        .iter()
        .filter(|l| !is_table_separator(l))
        .map(|l| split_row(l))
        .collect();

    if rows.is_empty() {
        return String::new();
    }

    let header = &rows[0];
    let body = &rows[1..];

    // 单列：直接列出
    if header.len() <= 1 {
        return rows
            .iter()
            .map(|r| format!("· {}", r.join(" ")))
            .collect::<Vec<_>>()
            .join("\n");
    }

    // 多列：首列作标题，其余列作 `列名：值`
    let mut out = Vec::new();
    for row in body {
        let title = row.first().cloned().unwrap_or_default();
        let mut parts = Vec::new();
        for (idx, cell) in row.iter().enumerate().skip(1) {
            let key = header.get(idx).cloned().unwrap_or_default();
            if cell.trim().is_empty() {
                continue;
            }
            if key.trim().is_empty() {
                parts.push(cell.trim().to_string());
            } else {
                parts.push(format!("{}：{}", key.trim(), cell.trim()));
            }
        }
        if parts.is_empty() {
            out.push(format!("· {}", title.trim()));
        } else {
            out.push(format!("· {}（{}）", title.trim(), parts.join("；")));
        }
    }

    if out.is_empty() {
        // 只有表头没有内容行：退化为列出表头
        return format!("· {}", header.join(" / "));
    }

    out.join("\n")
}

/// 按 `|` 拆分一行，去掉首尾空单元格。
fn split_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_matches('|');
    t.split('|').map(|c| c.trim().to_string()).collect()
}

/// 处理行内 Markdown 标记。
fn convert_inline(line: &str) -> String {
    let mut s = line.to_string();

    // 标题：`### 标题` → `标题`
    let trimmed_start = s.trim_start().to_string();
    if let Some(rest) = strip_heading(&trimmed_start) {
        let indent = s.len() - trimmed_start.len();
        s = format!("{}{}", " ".repeat(indent), rest);
    }

    // 引用：`> 内容` → `内容`
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("> ") {
        s = rest.to_string();
    } else if let Some(rest) = t.strip_prefix('>') {
        s = rest.to_string();
    }

    // 列表符号统一：`- ` / `* ` / `+ ` → `· `
    let t = s.trim_start();
    let indent: String = s[..s.len() - t.len()].to_string();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            s = format!("{}· {}", indent, rest);
            break;
        }
    }
    // 有序列表保持数字，只规范空格
    // 任务列表 `- [ ] x` → `· [ ] x`
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("· [ ] ") {
        s = format!("{}· 待办 {}", indent, rest);
    } else if let Some(rest) = t.strip_prefix("· [x] ") {
        s = format!("{}· 完成 {}", indent, rest);
    }

    // 行内代码 `` `code` `` → `code`
    s = remove_inline_code(&s);

    // 粗体/斜体/删除线
    s = remove_emphasis(&s);

    // 链接 `[文字](url)` → `文字 (url)`
    s = convert_links(&s);

    // 水平线 `---` / `***` → 短横线
    let t = s.trim();
    if t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
    {
        s = "────────".to_string();
    }

    s.trim_end().to_string()
}

/// 去掉标题标记，返回正文。
fn strip_heading(line: &str) -> Option<String> {
    let hashes: usize = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    // `#标题` 或 `# 标题` 都算
    Some(rest.trim_start().to_string())
}

/// 去掉行内代码的反引号。
fn remove_inline_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_code = false;
    for ch in s.chars() {
        if ch == '`' {
            in_code = !in_code;
            continue;
        }
        out.push(ch);
    }
    out
}

/// 去掉粗体 `**x**`、斜体 `*x*`、删除线 `~~x~~`、下划线 `__x__` 的标记。
fn remove_emphasis(s: &str) -> String {
    let mut out = s.replace("**", "");
    out = out.replace("~~", "");
    // 下划线强调：仅当两侧都是字母/汉字时才当标记（避免误伤 snake_case）
    out = remove_underscore_emphasis(&out);

    // 单星号斜体：成对出现才处理
    out = remove_paired_single_asterisk(&out);
    out
}

/// 去掉 `_强调_`（**不碰** `foo_bar` 这种标识符）。
///
/// 判据（对齐 CommonMark）：`_` 强调要求**词边界** ——
/// 起始 `_` 前面必须是行首/空白/标点（不能紧邻字母数字），
/// 结束 `_` 后面同理。这样 `tool_call_id`、`snake_case` 这类标识符不会被误伤。
fn remove_underscore_emphasis(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;

    while i < chars.len() {
        if chars[i] == '_' && is_word_boundary_before(&chars, i) {
            // 找配对的结束 `_`：中间不能有空白，且结束 `_` 后必须是词边界
            let mut j = i + 1;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '_' && is_word_boundary_after(&chars, j) {
                    found = Some(j);
                    break;
                }
                if chars[j].is_whitespace() {
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                if end > i + 1 {
                    // 是强调：跳过标记、保留内容
                    for c in &chars[i + 1..end] {
                        out.push(*c);
                    }
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

/// 位置 `i` 之前是否为词边界（行首或非字母数字）。
fn is_word_boundary_before(chars: &[char], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let prev = chars[i - 1];
    !prev.is_alphanumeric()
}

/// 位置 `i` 之后是否为词边界（行尾或非字母数字）。
fn is_word_boundary_after(chars: &[char], i: usize) -> bool {
    if i + 1 >= chars.len() {
        return true;
    }
    let next = chars[i + 1];
    !next.is_alphanumeric()
}

/// 去掉成对的单星号（斜体），保留文字。
fn remove_paired_single_asterisk(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut pending: Option<usize> = None; // 已遇到的单个 `*` 位置

    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '*' {
            match pending {
                None => {
                    pending = Some(out.len());
                    i += 1;
                    continue;
                }
                Some(mark) => {
                    // 配对成功：中间的文本已写入，只需忽略这对标记
                    let _ = mark;
                    pending = None;
                    i += 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    // 落单的 `*` 还原（避免吃掉乘号等）
    if let Some(mark) = pending {
        let mut with_star = out[..mark].to_string();
        with_star.push('*');
        with_star.push_str(&out[mark..]);
        return with_star;
    }

    out
}

/// `[文字](url)` → `文字 (url)`
fn convert_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        if chars[i] == '[' {
            // 找 `](`
            let mut j = i + 1;
            let mut text_end = None;
            while j + 1 < chars.len() {
                if chars[j] == ']' && chars[j + 1] == '(' {
                    text_end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(te) = text_end {
                // 找右括号
                let mut k = te + 2;
                let mut url_end = None;
                while k < chars.len() {
                    if chars[k] == ')' {
                        url_end = Some(k);
                        break;
                    }
                    k += 1;
                }
                if let Some(ue) = url_end {
                    let text: String = chars[i + 1..te].iter().collect();
                    let url: String = chars[te + 2..ue].iter().collect();
                    out.push_str(&text);
                    if !url.is_empty() {
                        out.push_str(&format!(" ({})", url));
                    }
                    i = ue + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_bold_markers() {
        assert_eq!(markdown_to_plain("这是**粗体**文字").trim(), "这是粗体文字");
    }

    #[test]
    fn strips_italic_markers() {
        assert_eq!(markdown_to_plain("这是*斜体*文字").trim(), "这是斜体文字");
    }

    #[test]
    fn keeps_underscore_identifiers_intact() {
        // snake_case 不能被当成强调
        assert_eq!(
            markdown_to_plain("字段名 tool_call_id").trim(),
            "字段名 tool_call_id"
        );
    }

    #[test]
    fn strips_heading_markers() {
        assert_eq!(markdown_to_plain("## 核心").trim(), "核心");
        assert_eq!(markdown_to_plain("###没有空格").trim(), "没有空格");
    }

    #[test]
    fn strips_inline_code_backticks() {
        assert_eq!(
            markdown_to_plain("用 `cargo test` 验证").trim(),
            "用 cargo test 验证"
        );
    }

    #[test]
    fn converts_table_to_indented_list() {
        let md = "| 模块 | 说明 |\n|---|---|\n| yq-core | 五工具 |\n| yq-llm | 模型层 |";
        let plain = markdown_to_plain(md);
        assert!(!plain.contains('|'), "不应残留竖杠：{}", plain);
        assert!(plain.contains("yq-core"), "应保留内容");
        assert!(plain.contains("yq-llm"));
        assert!(plain.contains('·'), "应转成列表形式");
    }

    #[test]
    fn normalizes_list_markers() {
        assert_eq!(markdown_to_plain("- 项目一").trim(), "· 项目一");
        assert_eq!(markdown_to_plain("* 项目二").trim(), "· 项目二");
    }

    #[test]
    fn converts_links() {
        assert_eq!(
            markdown_to_plain("[文档](https://example.com)").trim(),
            "文档 (https://example.com)"
        );
    }

    #[test]
    fn strips_blockquote_marker() {
        assert_eq!(markdown_to_plain("> 引用内容").trim(), "引用内容");
    }

    #[test]
    fn horizontal_rule_becomes_line() {
        assert_eq!(markdown_to_plain("---").trim(), "────────");
    }

    #[test]
    fn real_world_llm_output() {
        let md = "**核心**\n- Velocity-CTD 4.2.1（代理层）\n- Paper 25566\n\n| 模块 | 职责 |\n|---|---|\n| auth | 令牌管理 |\n\n（注：反机器人机制较严）";
        let plain = markdown_to_plain(md);
        assert!(!plain.contains("**"), "不应残留粗体标记");
        assert!(!plain.contains('|'), "不应残留表格竖杠");
        assert!(plain.contains("核心"));
        assert!(plain.contains("Velocity-CTD 4.2.1"));
        assert!(plain.contains("auth"));
    }

    #[test]
    fn plain_text_passes_through_mostly_unchanged() {
        let txt = "这是一段普通文本，没有标记。";
        assert_eq!(markdown_to_plain(txt).trim(), txt);
    }

    #[test]
    fn empty_input_is_safe() {
        assert_eq!(markdown_to_plain(""), "");
    }

    #[test]
    fn preserves_code_block_content() {
        // 代码块的三反引号应被去掉，内容保留
        let md = "```rust\nfn main() {}\n```";
        let plain = markdown_to_plain(md);
        assert!(!plain.contains("```"));
        assert!(plain.contains("fn main() {}"));
    }

    #[test]
    fn adapt_markdown_keeps_rich_syntax_and_only_converts_tables() {
        let md = "## 总结\n**核心** 用 `cargo test` 看 [文档](https://bot.qq.com)\n\n| 模块 | 说明 |\n|---|---|\n| **auth** | 令牌管理 |\n| api | 消息接口 |\n\n> 提示：正常";
        let adapted = adapt_markdown_for_qq(md);
        assert!(adapted.contains("## 总结"), "标题应原样保留: {adapted}");
        assert!(adapted.contains("**核心**"), "粗体应原样保留: {adapted}");
        assert!(
            adapted.contains("`cargo test`"),
            "行内代码应原样保留: {adapted}"
        );
        assert!(
            adapted.contains("[文档](https://bot.qq.com)"),
            "链接应原样保留: {adapted}"
        );
        assert!(
            adapted.contains("> 提示：正常"),
            "引用应原样保留: {adapted}"
        );
        assert!(
            !adapted.contains('|'),
            "表格竖杠必须适配为缩进列表: {adapted}"
        );
        assert!(
            adapted.contains("· **auth**（说明：令牌管理）"),
            "表格行应适配保留内联格式: {adapted}"
        );
    }

    #[test]
    fn adapt_markdown_does_not_touch_pipes_inside_code_fence() {
        let md = "```text\n| col1 | col2 |\n|---|---|\n| a | b |\n```";
        let adapted = adapt_markdown_for_qq(md);
        assert_eq!(adapted, md, "代码块内的表格示例不得被改写");
    }

    #[test]
    fn needs_markdown_detects_rich_vs_plain_and_sysmsg() {
        assert!(needs_markdown("## 标题"));
        assert!(needs_markdown("这是**粗体**文字"));
        assert!(needs_markdown("这是*斜体*文字"));
        assert!(needs_markdown("这是~~删除线~~"));
        assert!(needs_markdown("运行 `cargo test`"));
        assert!(needs_markdown("```rust\nfn main() {}\n```"));
        assert!(needs_markdown("[QQ文档](https://bot.qq.com)"));
        assert!(needs_markdown("- 列表项"));
        assert!(needs_markdown("1. 有序项"));
        assert!(needs_markdown("> 引用"));
        assert!(needs_markdown("---"));

        // 纯文本与系统消息结构化模板不应误判为 Markdown
        assert!(!needs_markdown("你好，今天天气不错。"));
        assert!(!needs_markdown("字段名 tool_call_id 和 snake_case"));
        assert!(!needs_markdown(
            "✦ 会话已重置\n◆ 模型：LongCat-2.5\n◆ 提供方：localgw\n◇ 历史已清空，从这条消息重新开始"
        ));
        assert!(!needs_markdown(
            "✦ 本会话用量\n◆ 模型：LongCat-2.5\n· 输入 1000 tokens\n· 输出 500 tokens\n· 合计 1500 tokens · 5 轮 · 平均每轮 300"
        ));
    }
}
