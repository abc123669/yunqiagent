// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 文件状态快照缓存、行尾规范化、原子落盘与紧凑统一 Diff 生成器。
//!
//! 为 `read` / `write` / `edit` / `apply_patch` 提供统一基础设施：
//! - **过期写入保护（Stale-Write Guard）**：`read` 读取文件时记录 SHA-256、字节长度、
//!   修改时间与行尾风格；写入前校验磁盘内容是否已发生外部漂移，避免静默覆盖他人改动。
//! - **CRLF 保留与行尾规范化**：跨 Windows/Unix 保持原文件行尾风格，绝不引入混杂换行。
//! - **Unicode 标点归一化**：统一智能引号、长短破折号、不换行空格与省略号，支撑多级回退匹配。
//! - **原子写入**：同目录临时文件 + 刷盘 + `rename`（跨设备自动降级为复制并清理临时文件）。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

/// 单次文件读取的快照元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSnapshot {
    pub mtime: Option<SystemTime>,
    pub sha256: String,
    pub byte_len: u64,
    pub crlf: bool,
    pub total_lines: usize,
}

/// 线程安全的文件状态缓存（按规范化路径索引）。
#[derive(Debug, Clone, Default)]
pub struct FileStateCache {
    entries: Arc<Mutex<HashMap<PathBuf, FileSnapshot>>>,
}

impl FileStateCache {
    /// 创建空的文件状态缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 复用外部持有的共享映射。
    pub fn from_shared(entries: Arc<Mutex<HashMap<PathBuf, FileSnapshot>>>) -> Self {
        Self { entries }
    }

    /// 获取底层共享句柄。
    pub fn shared(&self) -> Arc<Mutex<HashMap<PathBuf, FileSnapshot>>> {
        Arc::clone(&self.entries)
    }

    /// 记录一次文件读取或写入后的最新快照。
    pub fn record_read(&self, path: impl AsRef<Path>, raw_bytes: &[u8]) -> FileSnapshot {
        let key = normalize_cache_key(path.as_ref());
        let mtime = std::fs::metadata(&key)
            .or_else(|_| std::fs::metadata(path.as_ref()))
            .ok()
            .and_then(|meta| meta.modified().ok());
        let snapshot = FileSnapshot {
            mtime,
            sha256: sha256_hex(raw_bytes),
            byte_len: raw_bytes.len() as u64,
            crlf: detect_crlf(raw_bytes),
            total_lines: count_lines(raw_bytes),
        };
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, snapshot.clone());
        snapshot
    }

    /// 查询某路径最近一次记录的快照。
    pub fn get(&self, path: impl AsRef<Path>) -> Option<FileSnapshot> {
        let key = normalize_cache_key(path.as_ref());
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).cloned()
    }

    /// 移除已删除文件的快照记录。
    pub fn invalidate(&self, path: impl AsRef<Path>) {
        let key = normalize_cache_key(path.as_ref());
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key);
    }

    /// 当前缓存的快照数量。
    pub fn len(&self) -> usize {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    /// 缓存是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 写入前校验文件是否在磁盘上发生外部漂移。
    ///
    /// - 若缓存中未记录过该文件（如新建文件或首次直写），返回 `Ok(None)`；
    /// - 若记录过且当前磁盘内容 SHA-256 与快照一致，返回 `Ok(Some(snapshot))`；
    /// - 若磁盘文件被删除、无法读取或内容已变化，返回 `Err(诊断说明)` 拒绝覆盖。
    pub fn check_fresh_for_write(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<Option<FileSnapshot>, String> {
        let path_ref = path.as_ref();
        let key = normalize_cache_key(path_ref);
        let Some(expected) = ({
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&key).cloned()
        }) else {
            return Ok(None);
        };

        let meta = match std::fs::metadata(path_ref) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "文件 {} 自上次读取后已被删除或移动，请先重新确认后再写入",
                    path_ref.display()
                ));
            }
            Err(err) => {
                return Err(format!(
                    "无法校验文件 {} 的当前状态: {err}",
                    path_ref.display()
                ));
            }
        };

        let current_len = meta.len();
        let current_bytes = std::fs::read(path_ref)
            .map_err(|err| format!("无法读取文件 {} 以校验一致性: {err}", path_ref.display()))?;
        let current_sha = sha256_hex(&current_bytes);

        if current_sha != expected.sha256 || current_len != expected.byte_len {
            let old_short = &expected.sha256[..expected.sha256.len().min(12)];
            let new_short = &current_sha[..current_sha.len().min(12)];
            return Err(format!(
                "文件 {} 自上次读取后已在磁盘上被修改（sha256 {old_short} -> {new_short}，大小 {} -> {} 字节）；请先重新 read 获取最新内容再修改",
                path_ref.display(),
                expected.byte_len,
                current_len,
            ));
        }

        Ok(Some(expected))
    }
}

/// 计算字节切片的 64 位小写十六进制 SHA-256。
pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 判断原始字节是否以 CRLF (`\r\n`) 为主行尾风格。
///
/// 统计 `\r\n` 数量与裸 `\n` 数量：至少存在一个 `\r\n` 且 `\r\n` 不少于裸 `\n` 时判定为 CRLF。
pub fn detect_crlf(bytes: impl AsRef<[u8]>) -> bool {
    let raw = bytes.as_ref();
    let mut crlf_count = 0usize;
    let mut lf_only_count = 0usize;
    let mut idx = 0usize;
    while idx < raw.len() {
        if raw[idx] == b'\n' {
            if idx > 0 && raw[idx - 1] == b'\r' {
                crlf_count += 1;
            } else {
                lf_only_count += 1;
            }
        }
        idx += 1;
    }
    crlf_count > 0 && crlf_count >= lf_only_count
}

/// 将文本统一规范化为 LF (`crlf == false`) 或 CRLF (`crlf == true`)，避免产生 `\r\r\n`。
pub fn normalize_line_endings(text: &str, crlf: bool) -> String {
    let mut lf = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            lf.push('\n');
        } else {
            lf.push(ch);
        }
    }
    if !crlf {
        return lf;
    }
    let mut out = String::with_capacity(lf.len() + lf.bytes().filter(|&b| b == b'\n').count());
    for ch in lf.chars() {
        if ch == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(ch);
        }
    }
    out
}

/// 统计字节流中的行数（与 Rust `str::lines().count()` 语义完全一致）。
pub fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let mut lines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() != Some(&b'\n') {
        lines += 1;
    }
    lines
}

/// 将常见 Unicode 标点与空白归一化为 ASCII 等价物（智能引号、破折号、不换行空格、省略号）。
pub fn normalize_unicode_punctuation(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => out.push('"'),
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => out.push('-'),
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => {
                out.push(' ')
            }
            '\u{2026}' => out.push_str("..."),
            other => out.push(other),
        }
    }
    out
}

/// 同目录临时文件 + `sync_all` + `rename` 原子写入（跨设备或 rename 受限时回退为复制并清理）。
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    let parent_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

    let mut tmp_path = None;
    let mut tmp_file = None;
    for _ in 0..16 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate =
            parent_dir.join(format!(".yq-tmp-{base_name}-{}-{seq}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                tmp_path = Some(candidate);
                tmp_file = Some(file);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let (Some(tmp_path), Some(mut file)) = (tmp_path, tmp_file) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "无法创建原子写入临时文件",
        ));
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        let _ = file.sync_all();
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Some(perms) = existing_perms {
        let _ = std::fs::set_permissions(&tmp_path, perms);
    }

    match std::fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // 跨设备或 Windows 目标暂时不可 rename 时回退为复制写入并清理临时文件。
            match std::fs::copy(&tmp_path, path) {
                Ok(_) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    Ok(())
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    Err(rename_err)
                }
            }
        }
    }
}

/// 异步版原子写入（放到 `spawn_blocking` 执行，避免阻塞 Tokio 工作线程）。
pub async fn atomic_write_bytes_async(path: PathBuf, bytes: Vec<u8>) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || atomic_write_bytes(&path, &bytes))
        .await
        .map_err(|err| std::io::Error::other(format!("原子写入后台任务异常: {err}")))?
}

/// 生成紧凑的统一 Diff（Unified Diff）片段，供 `edit` 与 `apply_patch` 回报精确变更。
pub fn compact_unified_diff(
    display_path: &str,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
    max_diff_lines: usize,
) -> String {
    let old_norm = normalize_line_endings(old_text, false);
    let new_norm = normalize_line_endings(new_text, false);
    if old_norm == new_norm {
        return format!("--- a/{display_path}\n+++ b/{display_path}\n(无文本差异)");
    }

    let old_lines: Vec<&str> = old_norm.lines().collect();
    let new_lines: Vec<&str> = new_norm.lines().collect();

    let ops = diff_lines(&old_lines, &new_lines);
    let hunks = group_diff_hunks(&ops, context_lines);

    let mut out = format!("--- a/{display_path}\n+++ b/{display_path}\n");
    let mut emitted_lines = 0usize;
    let mut truncated = false;

    for hunk in hunks {
        if emitted_lines >= max_diff_lines {
            truncated = true;
            break;
        }
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len
        ));
        emitted_lines += 1;

        for entry in hunk.lines {
            if emitted_lines >= max_diff_lines {
                truncated = true;
                break;
            }
            match entry {
                DiffLine::Equal(line) => {
                    out.push(' ');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffLine::Delete(line) => {
                    out.push('-');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffLine::Insert(line) => {
                    out.push('+');
                    out.push_str(line);
                    out.push('\n');
                }
            }
            emitted_lines += 1;
        }
        if truncated {
            break;
        }
    }

    if truncated {
        out.push_str("... [diff 已截断]\n");
    }
    out.trim_end_matches('\n').to_string()
}

#[derive(Debug, Clone, Copy)]
enum DiffLine<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

struct DiffHunk<'a> {
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
    lines: Vec<DiffLine<'a>>,
}

/// 先剥离首尾公共前缀/后缀，再对中间窗口做 LCS diff（超大窗口自动退化为整块替换，防止 O(N*M) 内存爆炸）。
fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffLine<'a>> {
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }

    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > prefix && new_end > prefix && old[old_end - 1] == new[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mut out = Vec::with_capacity(old.len().max(new.len()) + 8);
    for &line in &old[..prefix] {
        out.push(DiffLine::Equal(line));
    }

    let mid_old = &old[prefix..old_end];
    let mid_new = &new[prefix..new_end];
    let cell_budget = 250_000usize;

    if mid_old.len().saturating_mul(mid_new.len()) <= cell_budget {
        let rows = mid_old.len() + 1;
        let cols = mid_new.len() + 1;
        let mut dp = vec![0u32; rows * cols];
        for i in (0..mid_old.len()).rev() {
            for j in (0..mid_new.len()).rev() {
                dp[i * cols + j] = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < mid_old.len() && j < mid_new.len() {
            if mid_old[i] == mid_new[j] {
                out.push(DiffLine::Equal(mid_old[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                out.push(DiffLine::Delete(mid_old[i]));
                i += 1;
            } else {
                out.push(DiffLine::Insert(mid_new[j]));
                j += 1;
            }
        }
        while i < mid_old.len() {
            out.push(DiffLine::Delete(mid_old[i]));
            i += 1;
        }
        while j < mid_new.len() {
            out.push(DiffLine::Insert(mid_new[j]));
            j += 1;
        }
    } else {
        for &line in mid_old {
            out.push(DiffLine::Delete(line));
        }
        for &line in mid_new {
            out.push(DiffLine::Insert(line));
        }
    }

    for &line in &old[old_end..] {
        out.push(DiffLine::Equal(line));
    }
    out
}

fn group_diff_hunks<'a>(ops: &[DiffLine<'a>], context: usize) -> Vec<DiffHunk<'a>> {
    let mut change_indices = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffLine::Equal(_)) {
            change_indices.push(idx);
        }
    }
    if change_indices.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }

    let mut old_pos_before = vec![1usize; ops.len() + 1];
    let mut new_pos_before = vec![1usize; ops.len() + 1];
    let mut o = 1usize;
    let mut n = 1usize;
    for (idx, op) in ops.iter().enumerate() {
        old_pos_before[idx] = o;
        new_pos_before[idx] = n;
        match op {
            DiffLine::Equal(_) => {
                o += 1;
                n += 1;
            }
            DiffLine::Delete(_) => o += 1,
            DiffLine::Insert(_) => n += 1,
        }
    }
    old_pos_before[ops.len()] = o;
    new_pos_before[ops.len()] = n;

    ranges
        .into_iter()
        .map(|(start, end)| {
            let slice = &ops[start..end];
            let old_len = slice
                .iter()
                .filter(|op| matches!(op, DiffLine::Equal(_) | DiffLine::Delete(_)))
                .count();
            let new_len = slice
                .iter()
                .filter(|op| matches!(op, DiffLine::Equal(_) | DiffLine::Insert(_)))
                .count();
            let old_start = if old_len == 0 {
                old_pos_before[start].saturating_sub(1)
            } else {
                old_pos_before[start]
            };
            let new_start = if new_len == 0 {
                new_pos_before[start].saturating_sub(1)
            } else {
                new_pos_before[start]
            };
            DiffHunk {
                old_start,
                old_len,
                new_start,
                new_len,
                lines: slice.to_vec(),
            }
        })
        .collect()
}

fn normalize_cache_key(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return strip_verbatim(&canonical);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    lexical_normalize(&abs)
}

fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    PathBuf::from(rest)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::ParentDir) | None => out.push(".."),
                Some(Component::RootDir) | Some(Component::Prefix(_)) | Some(Component::CurDir) => {
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "yq-file-state-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn detects_staleness_when_file_drifts_or_is_deleted_on_disk() {
        let scratch = Scratch::new("stale");
        let file = scratch.path().join("demo.rs");
        let initial = b"fn main() {\n    println!(\"v1\");\n}\n";
        std::fs::write(&file, initial).unwrap();

        let cache = FileStateCache::new();
        // 未记录过快照的文件允许直接通过并返回 None。
        assert!(cache.check_fresh_for_write(&file).unwrap().is_none());

        let snap = cache.record_read(&file, initial);
        assert_eq!(snap.total_lines, 3);
        assert_eq!(snap.byte_len, initial.len() as u64);
        assert!(!snap.crlf);
        assert_eq!(snap.sha256.len(), 64);

        // 内容未变时校验通过并返回快照。
        let fresh = cache.check_fresh_for_write(&file).unwrap();
        assert_eq!(fresh, Some(snap));

        // 外部进程修改磁盘内容（哪怕长度完全相同，且在同一毫秒内）也必须检出漂移。
        let mutated = b"fn main() {\n    println!(\"v2\");\n}\n";
        assert_eq!(initial.len(), mutated.len());
        std::fs::write(&file, mutated).unwrap();

        let err = cache.check_fresh_for_write(&file).unwrap_err();
        assert!(err.contains("已在磁盘上被修改"), "{err}");

        // 重新读取后恢复一致。
        cache.record_read(&file, mutated);
        assert!(cache.check_fresh_for_write(&file).unwrap().is_some());

        // 磁盘文件被删除也必须被拒绝。
        std::fs::remove_file(&file).unwrap();
        let err = cache.check_fresh_for_write(&file).unwrap_err();
        assert!(err.contains("已被删除"), "{err}");
    }

    #[test]
    fn detects_and_preserves_crlf_without_double_cr() {
        let crlf_bytes = b"line1\r\nline2\r\nline3\r\n";
        let lf_bytes = b"line1\nline2\nline3\n";

        assert!(detect_crlf(crlf_bytes));
        assert!(!detect_crlf(lf_bytes));
        assert!(!detect_crlf(b"single line without newline"));
        assert!(!detect_crlf(b""));

        assert_eq!(normalize_line_endings("a\r\nb\nc\r", false), "a\nb\nc\n");
        assert_eq!(
            normalize_line_endings("a\r\nb\nc\r\n", true),
            "a\r\nb\r\nc\r\n"
        );

        // 通过快照缓存端到端验证 CRLF 保留。
        let scratch = Scratch::new("crlf");
        let file = scratch.path().join("win.txt");
        std::fs::write(&file, crlf_bytes).unwrap();
        let cache = FileStateCache::new();
        let snap = cache.record_read(&file, crlf_bytes);
        assert!(snap.crlf);
        assert_eq!(snap.total_lines, 3);

        let updated_lf = "line1\nline2_patched\nline3\n";
        let encoded = normalize_line_endings(updated_lf, snap.crlf);
        assert_eq!(encoded, "line1\r\nline2_patched\r\nline3\r\n");
    }

    #[test]
    fn atomic_write_replaces_existing_file_cleanly() {
        let scratch = Scratch::new("atomic");
        let nested = scratch.path().join("a/b/config.toml");
        atomic_write_bytes(&nested, b"version = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "version = 1\n");

        atomic_write_bytes(&nested, b"version = 2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "version = 2\n");

        // 确认没有残留 .yq-tmp-* 临时文件。
        let leftovers: Vec<_> = std::fs::read_dir(nested.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".yq-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[test]
    fn compact_unified_diff_renders_clean_hunks() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nb\nC_NEW\nd\ne\n";
        let diff = compact_unified_diff("demo.txt", old, new, 1, 20);
        assert!(diff.contains("--- a/demo.txt"), "{diff}");
        assert!(diff.contains("+++ b/demo.txt"), "{diff}");
        assert!(diff.contains("-c\n+C_NEW\n"), "{diff}");
    }
}
