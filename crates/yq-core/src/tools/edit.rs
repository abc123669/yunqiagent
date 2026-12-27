// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! edit 工具 —— 四级确定性回退匹配、原子写入、CRLF 保留与统一 Diff 回报

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition, WorkspaceBoundary};
use crate::error::ToolError;
use crate::file_state::{
    FileStateCache, atomic_write_bytes_async, compact_unified_diff, detect_crlf,
    normalize_line_endings,
};

/// edit 工具。`boundary == None` 时不限制路径（交互操作员默认）。
#[derive(Debug, Clone, Default)]
pub struct EditTool {
    boundary: Option<WorkspaceBoundary>,
    file_state: Option<FileStateCache>,
}

impl EditTool {
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self {
            boundary,
            file_state: None,
        }
    }

    pub fn with_boundary_and_state(
        boundary: Option<WorkspaceBoundary>,
        file_state: Option<FileStateCache>,
    ) -> Self {
        Self {
            boundary,
            file_state,
        }
    }
}

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const EDIT_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"目标文件路径"},"old_string":{"type":"string","description":"被替换的原文"},"new_string":{"type":"string","description":"替换后的新文本"},"replace_all":{"type":"boolean","description":"是否替换所有匹配（默认 false）"}},"required":["path","old_string","new_string"]}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditMatchTier {
    Exact,
    TrailingWhitespace,
    CrlfNormalized,
    UnicodeNormalized,
}

impl EditMatchTier {
    fn label(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::TrailingWhitespace => "trailing-ws",
            Self::CrlfNormalized => "crlf/lf",
            Self::UnicodeNormalized => "unicode-punct",
        }
    }
}

struct EditOutcome {
    new_content: String,
    replaced: usize,
    tier: EditMatchTier,
}

#[async_trait]
impl Tool for EditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit",
            description: "在文件中精确替换指定文本片段",
            input_schema: EDIT_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw_path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("path"))?;

        let path_buf = super::resolve_tool_path(self.boundary.as_ref(), raw_path)?;
        let path = path_buf
            .to_str()
            .ok_or_else(|| ToolError::InvalidArguments("路径包含非 UTF-8 字符".to_string()))?;
        let old_string = args
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("old_string"))?;
        let new_string = args
            .get("new_string")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("new_string"))?;
        let replace_all = args
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if old_string.is_empty() {
            return Err(ToolError::InvalidArguments(
                "old_string 不能为空".to_string(),
            ));
        }

        if let Some(cache) = &self.file_state
            && let Err(msg) = cache.check_fresh_for_write(&path_buf)
        {
            return Err(ToolError::InvalidArguments(msg));
        }

        let raw_bytes = tokio::fs::read(&path_buf).await.map_err(ToolError::Io)?;
        let was_crlf = detect_crlf(&raw_bytes);
        let content = String::from_utf8(raw_bytes).map_err(|err| {
            ToolError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
        })?;

        let outcome = apply_4tier_edit(
            path,
            &content,
            old_string,
            new_string,
            replace_all,
            was_crlf,
        )?;
        let final_bytes = outcome.new_content.as_bytes().to_vec();

        atomic_write_bytes_async(path_buf.clone(), final_bytes.clone())
            .await
            .map_err(ToolError::Io)?;

        if let Some(cache) = &self.file_state {
            cache.record_read(&path_buf, &final_bytes);
        }

        let tier_note = if outcome.tier == EditMatchTier::Exact {
            String::new()
        } else {
            format!("（经由 {} 回退匹配）", outcome.tier.label())
        };
        let diff = compact_unified_diff(path, &content, &outcome.new_content, 2, 48);
        Ok(format!(
            "已在 {} 中替换 {} 处{}\n{}",
            path, outcome.replaced, tier_note, diff
        ))
    }
}

fn apply_4tier_edit(
    path: &str,
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    was_crlf: bool,
) -> Result<EditOutcome, ToolError> {
    let encoded_new_for_raw = if was_crlf && new_string.contains('\n') {
        normalize_line_endings(new_string, true)
    } else {
        new_string.to_string()
    };

    // Tier 1: Exact raw substring match
    let t1_spans = find_exact_spans(content, old_string);
    if !t1_spans.is_empty() {
        return finalize_spans(
            path,
            content,
            &t1_spans,
            &encoded_new_for_raw,
            replace_all,
            EditMatchTier::Exact,
            false,
        );
    }

    // Tier 2: Trailing horizontal whitespace normalized (preserving original line endings)
    let t2_spans = find_mapped_spans(content, old_string, false);
    if !t2_spans.is_empty() {
        return finalize_spans(
            path,
            content,
            &t2_spans,
            &encoded_new_for_raw,
            replace_all,
            EditMatchTier::TrailingWhitespace,
            false,
        );
    }

    // Tier 3: CRLF/LF normalized (exact first, then trailing-ws on LF view)
    let lf_content = normalize_line_endings(content, false);
    let lf_old = normalize_line_endings(old_string, false);
    let lf_new = normalize_line_endings(new_string, false);

    let t3_exact = find_exact_spans(&lf_content, &lf_old);
    if !t3_exact.is_empty() {
        return finalize_spans(
            path,
            &lf_content,
            &t3_exact,
            &lf_new,
            replace_all,
            EditMatchTier::CrlfNormalized,
            was_crlf,
        );
    }
    let t3_rstrip = find_mapped_spans(&lf_content, &lf_old, false);
    if !t3_rstrip.is_empty() {
        return finalize_spans(
            path,
            &lf_content,
            &t3_rstrip,
            &lf_new,
            replace_all,
            EditMatchTier::CrlfNormalized,
            was_crlf,
        );
    }

    // Tier 4: Unicode punctuation normalized (+ CRLF/LF + trailing-ws)
    let t4_spans = find_mapped_spans(&lf_content, &lf_old, true);
    if !t4_spans.is_empty() {
        return finalize_spans(
            path,
            &lf_content,
            &t4_spans,
            &lf_new,
            replace_all,
            EditMatchTier::UnicodeNormalized,
            was_crlf,
        );
    }

    Err(ToolError::InvalidArguments(format!(
        "在 {path} 中未找到待替换文本（已尝试 exact / trailing-ws / crlf / unicode 四级匹配）"
    )))
}

fn finalize_spans(
    path: &str,
    base: &str,
    spans: &[(usize, usize)],
    replacement: &str,
    replace_all: bool,
    tier: EditMatchTier,
    reencode_crlf: bool,
) -> Result<EditOutcome, ToolError> {
    if spans.len() > 1 && !replace_all {
        let lines = spans
            .iter()
            .map(|&(start, _)| format!("第 {} 行", line_number_at_byte(base, start)))
            .collect::<Vec<_>>()
            .join("、");
        return Err(ToolError::InvalidArguments(format!(
            "待替换文本在 {path} 中出现 {} 次（{lines}），请使用 replace_all=true 或提供更精确的 old_string",
            spans.len()
        )));
    }

    let targets = if replace_all { spans } else { &spans[..1] };
    let replaced_text = replace_byte_spans(base, targets, replacement);
    let final_text = if reencode_crlf {
        normalize_line_endings(&replaced_text, true)
    } else {
        replaced_text
    };

    Ok(EditOutcome {
        new_content: final_text,
        replaced: targets.len(),
        tier,
    })
}

fn find_exact_spans(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    haystack
        .match_indices(needle)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect()
}

/// 构建“行尾空白剥离 (+ 可选 Unicode 标点归一化)”视图及每个规范字节到原文字节区间的精确映射。
struct MappedView {
    norm: String,
    /// 每个 `norm` 字节对应的原文 `(orig_start, orig_end)` 字节范围。
    orig_spans: Vec<(usize, usize)>,
    /// 若 `norm[idx]` 为某行被剥离行尾空白后的最后一个字节，则记录该行含行尾空白在内的结束字节。
    stripped_line_end_after: Vec<Option<usize>>,
}

fn build_mapped_view(text: &str, unicode_norm: bool) -> MappedView {
    let mut norm = String::with_capacity(text.len());
    let mut orig_spans: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    let mut stripped_line_end_after: Vec<Option<usize>> = Vec::with_capacity(text.len());

    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        // 找到当前行尾（`\r\n`、`\n` 或 EOF）。
        let mut line_body_end = pos;
        while line_body_end < bytes.len() && bytes[line_body_end] != b'\n' {
            line_body_end += 1;
        }
        let has_cr = line_body_end > pos && bytes[line_body_end - 1] == b'\r';
        let content_end = if has_cr {
            line_body_end - 1
        } else {
            line_body_end
        };
        let next_pos = if line_body_end < bytes.len() {
            line_body_end + 1
        } else {
            line_body_end
        };

        // 剥离当前行尾水平空白 (`' '` / `'\t'`)。
        let mut trimmed_end = content_end;
        while trimmed_end > pos && matches!(bytes[trimmed_end - 1], b' ' | b'\t') {
            trimmed_end -= 1;
        }
        let had_trailing_ws = trimmed_end < content_end;

        let line_slice = &text[pos..trimmed_end];
        for (rel_idx, ch) in line_slice.char_indices() {
            let orig_start = pos + rel_idx;
            let orig_end = orig_start + ch.len_utf8();
            let mut buf = [0u8; 4];
            let encoded: &str = if unicode_norm && let Some(mapped) = normalize_unicode_char(ch) {
                mapped
            } else {
                ch.encode_utf8(&mut buf)
            };
            norm.push_str(encoded);
            for _ in 0..encoded.len() {
                orig_spans.push((orig_start, orig_end));
                stripped_line_end_after.push(None);
            }
        }

        if had_trailing_ws
            && !line_slice.is_empty()
            && let Some(last) = stripped_line_end_after.last_mut()
        {
            *last = Some(content_end);
        }

        // 保留原始行尾字节 (`\r\n` 或 `\n`)。
        for (offset, &byte) in bytes[content_end..next_pos].iter().enumerate() {
            let nl_idx = content_end + offset;
            let ch = byte as char;
            norm.push(ch);
            orig_spans.push((nl_idx, nl_idx + 1));
            stripped_line_end_after.push(None);
        }

        pos = next_pos;
    }

    MappedView {
        norm,
        orig_spans,
        stripped_line_end_after,
    }
}

fn normalize_pattern_for_view(pattern: &str, unicode_norm: bool) -> String {
    let view = build_mapped_view(pattern, unicode_norm);
    view.norm
}

fn find_mapped_spans(content: &str, old_string: &str, unicode_norm: bool) -> Vec<(usize, usize)> {
    let view = build_mapped_view(content, unicode_norm);
    let norm_old = normalize_pattern_for_view(old_string, unicode_norm);
    if norm_old.is_empty() {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut search_from = 0usize;
    while search_from <= view.norm.len() {
        let Some(rel) = view.norm[search_from..].find(&norm_old) else {
            break;
        };
        let m_start = search_from + rel;
        let m_end = m_start + norm_old.len();

        // 避免从多字节展开字符（如 `…` -> `...`）中间起止。
        let start_valid = m_start == 0 || view.orig_spans[m_start] != view.orig_spans[m_start - 1];
        let end_valid =
            m_end == view.norm.len() || view.orig_spans[m_end - 1] != view.orig_spans[m_end];

        if start_valid && end_valid {
            let orig_start = view.orig_spans[m_start].0;
            let mut orig_end = view.orig_spans[m_end - 1].1;
            let ends_at_line_boundary =
                m_end == view.norm.len() || matches!(view.norm.as_bytes()[m_end], b'\n' | b'\r');
            if ends_at_line_boundary && let Some(ws_end) = view.stripped_line_end_after[m_end - 1] {
                orig_end = orig_end.max(ws_end);
            }
            spans.push((orig_start, orig_end));
            search_from = m_end;
        } else {
            let step = view.norm[m_start..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            search_from = m_start + step;
        }
    }
    spans
}

fn normalize_unicode_char(ch: char) -> Option<&'static str> {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => Some("'"),
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => Some("\""),
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => Some("-"),
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => Some(" "),
        '\u{2026}' => Some("..."),
        _ => None,
    }
}

fn replace_byte_spans(base: &str, spans: &[(usize, usize)], replacement: &str) -> String {
    let mut out = String::with_capacity(base.len());
    let mut cursor = 0usize;
    for &(start, end) in spans {
        out.push_str(&base[cursor..start]);
        out.push_str(replacement);
        cursor = end;
    }
    out.push_str(&base[cursor..]);
    out
}

fn line_number_at_byte(text: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(text.len());
    text.as_bytes()[..clamped]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "yq-edit-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn supports_4tier_fallback_preserves_crlf_and_emits_unified_diff() {
        let scratch = Scratch::new("4tier");

        // Tier 2: 行尾空白回退（含换行符，Tier 1 精确子串不命中行尾多出的空格）
        let f_ws = scratch.0.join("ws.rs");
        std::fs::write(&f_ws, "let a = 1;   \nlet b = 2;  \n").unwrap();
        let out_ws = EditTool::default()
            .execute(json!({
                "path": f_ws.to_str().unwrap(),
                "old_string": "let b = 2;\n",
                "new_string": "let b = 42;\n"
            }))
            .await
            .unwrap();
        assert!(out_ws.contains("trailing-ws"), "{out_ws}");
        assert!(out_ws.contains("-let b = 2;"), "{out_ws}");
        assert!(out_ws.contains("+let b = 42;"), "{out_ws}");
        assert_eq!(
            std::fs::read_to_string(&f_ws).unwrap(),
            "let a = 1;   \nlet b = 42;\n"
        );

        // Tier 3: CRLF 归一化并保留原 CRLF 行尾
        let f_crlf = scratch.0.join("win.rs");
        std::fs::write(&f_crlf, b"fn a() {\r\n    let x = 1;\r\n}\r\n").unwrap();
        let out_crlf = EditTool::default()
            .execute(json!({
                "path": f_crlf.to_str().unwrap(),
                "old_string": "fn a() {\n    let x = 1;\n}",
                "new_string": "fn a() {\n    let x = 9;\n}"
            }))
            .await
            .unwrap();
        assert!(out_crlf.contains("crlf/lf"), "{out_crlf}");
        assert_eq!(
            std::fs::read(&f_crlf).unwrap(),
            b"fn a() {\r\n    let x = 9;\r\n}\r\n"
        );

        // Tier 4: Unicode 智能引号与破折号归一化
        let f_uni = scratch.0.join("note.md");
        std::fs::write(
            &f_uni,
            "Don\u{2019}t panic \u{2014} \u{201C}retry\u{201D}\n",
        )
        .unwrap();
        let out_uni = EditTool::default()
            .execute(json!({
                "path": f_uni.to_str().unwrap(),
                "old_string": "Don't panic - \"retry\"",
                "new_string": "Always retry"
            }))
            .await
            .unwrap();
        assert!(out_uni.contains("unicode-punct"), "{out_uni}");
        assert_eq!(std::fs::read_to_string(&f_uni).unwrap(), "Always retry\n");
    }

    #[tokio::test]
    async fn fails_closed_on_ambiguous_match_and_guards_stale_file() {
        let scratch = Scratch::new("guard");
        let file = scratch.0.join("dup.rs");
        std::fs::write(&file, "let x = 1;\nlet x = 1;\n").unwrap();

        let err = EditTool::default()
            .execute(json!({
                "path": file.to_str().unwrap(),
                "old_string": "let x = 1;",
                "new_string": "let x = 2;"
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("出现 2 次"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "let x = 1;\nlet x = 1;\n"
        );

        // 过期写入保护
        let cache = FileStateCache::new();
        cache.record_read(&file, b"let x = 1;\nlet x = 1;\n");
        std::fs::write(&file, "let x = 1;\nlet y = 9;\n").unwrap();
        let tool = EditTool::with_boundary_and_state(None, Some(cache));
        let stale = tool
            .execute(json!({
                "path": file.to_str().unwrap(),
                "old_string": "let x = 1;",
                "new_string": "let x = 2;"
            }))
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("已在磁盘上被修改"), "{stale}");
    }
}
