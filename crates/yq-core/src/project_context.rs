// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Deterministic Hierarchical Project Context, Path-Scoped Modular Rules & 3-Tier `SKILL.md` Loader.
//!
//! ## Architecture
//! 1. **Hierarchical Project Instructions (`.git` root -> `cwd`)**:
//!    - Locates `.git` root from `cwd` (falling back to `cwd` if outside git).
//!    - Walks deterministically from `root` down to `cwd`, loading
//!      `CLAUDE.md`, `AGENTS.md`, `YUNQI.md`, and `AGENTS.override.md` in strict precedence order
//!      (narrower directory overrides broader; `AGENTS.override.md` overrides `AGENTS.md`).
//!    - Expands `@import relative/path.md` directives with workspace confinement
//!      ([`WorkspaceBoundary`]) and DFS cycle detection (ignores fenced code blocks).
//! 2. **Path-Scoped Modular Rules (`.yunqi/rules/*.md`)**:
//!    - Parses YAML frontmatter (`globs: [...]` / `paths: [...]`, `description`, `always_apply`).
//!    - Lazily injects a rule ONLY when at least one active file path matches its globs
//!      (or when `always_apply: true`).
//! 3. **Explicit `max_bytes` Enforcement (default `32 KiB`, never silent)**:
//!    - Enforces `max_bytes` on the assembled instruction + active rule bundle.
//!    - Whenever truncation or omission occurs, prepends an explicit warning banner listing
//!      every truncated file (kept/original bytes) and every omitted file.
//! 4. **3-Tier `SKILL.md` Progressive Disclosure Loader**:
//!    - **Tier 0 (Boot Index)**: Scans configured skill directories for `<name>/SKILL.md`,
//!      parses YAML frontmatter (`name`, `description`, `tags`), and emits a compact index
//!      (~40 tokens/skill) without loading full skill bodies.
//!    - **Tier 1 (On-Demand Body)**: Loads the full `SKILL.md` markdown body for a chosen skill.
//!    - **Tier 2 (On-Demand Confined Resource)**: Loads supporting files inside `<skill_dir>/`
//!      (e.g. `references/...`, `scripts/...`) strictly confined to that skill directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::compaction::estimate_text_tokens;
use crate::repo_map::glob_match;
use crate::tools::WorkspaceBoundary;

/// Default maximum byte budget for assembled project context (`32 KiB`).
pub const DEFAULT_PROJECT_CONTEXT_MAX_BYTES: usize = 32 * 1024;

/// Deterministic per-directory instruction precedence order (earlier = broader, later = higher override).
pub const INSTRUCTION_FILENAMES: &[&str] =
    &["CLAUDE.md", "AGENTS.md", "YUNQI.md", "AGENTS.override.md"];

/// Hard safety caps for `@import` expansion.
const MAX_IMPORT_DEPTH: usize = 8;
const MAX_IMPORTS_PER_ROOT_FILE: usize = 64;
const MAX_SINGLE_FILE_BYTES: u64 = 512 * 1024;
const MAX_RULE_SCAN_DEPTH: usize = 4;
const MAX_TIER0_DESC_CHARS: usize = 140;

/// Errors returned by project context and skill loading operations.
#[derive(Debug, Error)]
pub enum ProjectContextError {
    #[error("I/O error accessing project context `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("path escape blocked outside `{root}`: `{requested}`")]
    PathEscape { root: PathBuf, requested: String },

    #[error("skill not found: `{0}`")]
    SkillNotFound(String),
}

/// Configuration for loading hierarchical project instructions and path-scoped rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectContextConfig {
    /// Maximum byte size of the rendered context bundle (default `32_768`).
    pub max_bytes: usize,
    /// Active file paths (relative to project root or absolute) used to match `.yunqi/rules/*.md`.
    pub active_paths: Vec<String>,
    /// Optional explicit workspace root override (if `None`, auto-detects `.git` root from `cwd`).
    pub root_override: Option<PathBuf>,
}

impl Default for ProjectContextConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_PROJECT_CONTEXT_MAX_BYTES,
            active_paths: Vec::new(),
            root_override: None,
        }
    }
}

/// Metadata and expanded content of a single loaded hierarchical instruction file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub display_path: String,
    pub filename: String,
    /// Monotonically increasing precedence rank (higher overrides lower).
    pub priority_rank: usize,
    pub content: String,
    pub imported_files: Vec<String>,
}

/// A parsed path-scoped modular rule under `.yunqi/rules/*.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedRule {
    pub path: PathBuf,
    pub display_path: String,
    pub description: Option<String>,
    pub globs: Vec<String>,
    pub always_apply: bool,
    pub body: String,
    pub matched_paths: Vec<String>,
}

/// Details of a file partially truncated due to `max_bytes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncatedFileInfo {
    pub display_path: String,
    pub kept_bytes: usize,
    pub original_bytes: usize,
}

/// Result of deterministic hierarchical project context assembly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectContextBundle {
    pub project_root: PathBuf,
    pub cwd: PathBuf,
    pub instructions: Vec<InstructionFile>,
    pub active_rules: Vec<ScopedRule>,
    pub skipped_rules: Vec<String>,
    pub truncated_files: Vec<TruncatedFileInfo>,
    pub omitted_files: Vec<String>,
    pub warnings: Vec<String>,
    pub rendered: String,
    pub total_bytes: usize,
    pub max_bytes: usize,
    pub was_truncated: bool,
}

/// Locate the nearest `.git` ancestor from `cwd` (supports both `.git/` directory and `.git` worktree file).
/// Falls back to canonicalized `cwd` if no `.git` marker exists.
pub fn find_project_root(cwd: &Path) -> PathBuf {
    let canonical = canonicalize_clean(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for ancestor in canonical.ancestors() {
        let git_marker = ancestor.join(".git");
        if git_marker.exists() {
            return ancestor.to_path_buf();
        }
    }
    canonical
}

/// Load hierarchical project instructions (`root -> cwd`), expand `@import` safely,
/// lazily inject matching `.yunqi/rules/*.md` rules, and enforce `max_bytes` with an explicit warning banner.
pub fn load_project_context(
    cwd: &Path,
    cfg: &ProjectContextConfig,
) -> Result<ProjectContextBundle, ProjectContextError> {
    let canonical_cwd = canonicalize_clean(cwd).map_err(|source| ProjectContextError::Io {
        path: cwd.to_path_buf(),
        source,
    })?;
    let project_root = match &cfg.root_override {
        Some(r) => canonicalize_clean(r).map_err(|source| ProjectContextError::Io {
            path: r.clone(),
            source,
        })?,
        None => find_project_root(&canonical_cwd),
    };

    let boundary = WorkspaceBoundary::open(&project_root).ok();
    let dir_chain = build_dir_chain(&project_root, &canonical_cwd);

    let mut warnings = Vec::new();
    let mut instructions = Vec::new();
    let mut priority_rank = 0usize;

    for dir in &dir_chain {
        for &filename in INSTRUCTION_FILENAMES {
            let candidate = dir.join(filename);
            let Ok(sym_meta) = fs::symlink_metadata(&candidate) else {
                continue;
            };
            if !sym_meta.file_type().is_symlink() && !sym_meta.is_file() {
                continue;
            }
            let Some(confined_file) = confine_readable_file(
                &project_root,
                boundary.as_ref(),
                &candidate,
                "instruction file",
                &mut warnings,
            ) else {
                continue;
            };
            let Ok(meta) = fs::metadata(&confined_file) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > MAX_SINGLE_FILE_BYTES {
                let rel = display_rel(&project_root, &candidate);
                warnings.push(format!(
                    "skipped oversized instruction file `{rel}` ({} bytes > {MAX_SINGLE_FILE_BYTES})",
                    meta.len()
                ));
                continue;
            }
            let raw = match fs::read_to_string(&confined_file) {
                Ok(s) => s,
                Err(err) => {
                    let rel = display_rel(&project_root, &candidate);
                    warnings.push(format!("failed to read `{rel}`: {err}"));
                    continue;
                }
            };

            let mut active_stack = vec![confined_file.clone()];
            let mut imported_files = Vec::new();
            let mut import_count = 0usize;
            let expanded = expand_imports(
                &raw,
                &confined_file,
                &project_root,
                boundary.as_ref(),
                &mut active_stack,
                &mut imported_files,
                &mut import_count,
                &mut warnings,
                0,
            );

            priority_rank += 1;
            instructions.push(InstructionFile {
                display_path: display_rel(&project_root, &candidate),
                path: candidate,
                filename: filename.to_string(),
                priority_rank,
                content: expanded,
                imported_files,
            });
        }
    }

    // Normalize active paths relative to project root for path-scoped rule matching.
    let normalized_active_paths =
        normalize_active_paths(&project_root, &canonical_cwd, &cfg.active_paths);
    let (active_rules, skipped_rules) = load_scoped_rules(
        &project_root,
        &canonical_cwd,
        boundary.as_ref(),
        &normalized_active_paths,
        &mut warnings,
    );

    // Build ordered sections: hierarchical instructions (root -> cwd) followed by active path-scoped rules.
    let mut sections: Vec<(String, String)> = Vec::new();
    for inst in &instructions {
        let block = format!(
            "<!-- instruction [priority={}]: {} -->\n{}",
            inst.priority_rank,
            inst.display_path,
            inst.content.trim_end()
        );
        sections.push((inst.display_path.clone(), block));
    }
    for rule in &active_rules {
        let matched = if rule.always_apply && rule.matched_paths.is_empty() {
            "always_apply".to_string()
        } else {
            rule.matched_paths.join(", ")
        };
        let block = format!(
            "<!-- rule [matched={}]: {} -->\n{}",
            matched,
            rule.display_path,
            rule.body.trim_end()
        );
        sections.push((rule.display_path.clone(), block));
    }

    let (rendered, truncated_files, omitted_files, was_truncated) =
        assemble_with_budget(&sections, cfg.max_bytes);
    if was_truncated {
        warnings.push(format!(
            "project context exceeded max_bytes ({} B): {} truncated, {} omitted",
            cfg.max_bytes,
            truncated_files.len(),
            omitted_files.len()
        ));
    }

    let total_bytes = rendered.len();
    Ok(ProjectContextBundle {
        project_root,
        cwd: canonical_cwd,
        instructions,
        active_rules,
        skipped_rules,
        truncated_files,
        omitted_files,
        warnings,
        rendered,
        total_bytes,
        max_bytes: cfg.max_bytes,
        was_truncated,
    })
}

fn build_dir_chain(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    if let Ok(rel) = cwd.strip_prefix(root) {
        let mut chain = vec![root.to_path_buf()];
        let mut cur = root.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            chain.push(cur.clone());
        }
        chain
    } else {
        vec![cwd.to_path_buf()]
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_imports(
    content: &str,
    current_file: &Path,
    project_root: &Path,
    boundary: Option<&WorkspaceBoundary>,
    active_stack: &mut Vec<PathBuf>,
    imported_files: &mut Vec<String>,
    import_count: &mut usize,
    warnings: &mut Vec<String>,
    depth: usize,
) -> String {
    let mut out = String::with_capacity(content.len());
    let mut in_fence = false;
    let mut fence_marker: &'static str = "";

    for (line_idx, raw_line) in content.lines().enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let trimmed = raw_line.trim();
        if !in_fence {
            if trimmed.starts_with("```") {
                in_fence = true;
                fence_marker = "```";
                out.push_str(raw_line);
                continue;
            }
            if trimmed.starts_with("~~~") {
                in_fence = true;
                fence_marker = "~~~";
                out.push_str(raw_line);
                continue;
            }
        } else {
            if trimmed.starts_with(fence_marker) {
                in_fence = false;
                fence_marker = "";
            }
            out.push_str(raw_line);
            continue;
        }

        let Some(import_target_raw) = parse_import_directive(trimmed) else {
            out.push_str(raw_line);
            continue;
        };

        if depth >= MAX_IMPORT_DEPTH {
            warnings.push(format!(
                "@import depth limit ({MAX_IMPORT_DEPTH}) exceeded for `{import_target_raw}`"
            ));
            out.push_str(&format!(
                "<!-- @import skipped (max depth): {import_target_raw} -->"
            ));
            continue;
        }
        if *import_count >= MAX_IMPORTS_PER_ROOT_FILE {
            warnings.push(format!(
                "@import count limit ({MAX_IMPORTS_PER_ROOT_FILE}) exceeded at `{import_target_raw}`"
            ));
            out.push_str(&format!(
                "<!-- @import skipped (max imports): {import_target_raw} -->"
            ));
            continue;
        }

        // Reject absolute/rooted paths, NUL bytes, or Windows drive-prefixed targets immediately.
        if import_target_raw.contains('\0')
            || import_target_raw.starts_with('/')
            || import_target_raw.starts_with('\\')
            || Path::new(import_target_raw).is_absolute()
            || looks_like_windows_drive_path(import_target_raw)
        {
            warnings.push(format!(
                "@import path escape blocked (absolute path): `{import_target_raw}`"
            ));
            out.push_str(&format!(
                "<!-- @import blocked (path escape): {import_target_raw} -->"
            ));
            continue;
        }

        let parent_dir = current_file.parent().unwrap_or(project_root);
        let joined = parent_dir.join(import_target_raw);

        // Enforce strict workspace confinement (handles `..` and symlink escapes).
        let confined = match boundary {
            Some(b) => match b.confine(&joined) {
                Ok(p) => p,
                Err(_) => {
                    warnings.push(format!(
                        "@import path escape blocked outside workspace: `{import_target_raw}`"
                    ));
                    out.push_str(&format!(
                        "<!-- @import blocked (path escape): {import_target_raw} -->"
                    ));
                    continue;
                }
            },
            None => joined,
        };

        let canonical_target = match canonicalize_clean(&confined) {
            Ok(p) => p,
            Err(_) => {
                warnings.push(format!("@import target not found: `{import_target_raw}`"));
                out.push_str(&format!("<!-- @import missing: {import_target_raw} -->"));
                continue;
            }
        };

        // Double-check canonical target stays inside project_root even after symlink resolution.
        if !canonical_target.starts_with(project_root) {
            warnings.push(format!(
                "@import path escape blocked after canonicalization: `{import_target_raw}`"
            ));
            out.push_str(&format!(
                "<!-- @import blocked (path escape): {import_target_raw} -->"
            ));
            continue;
        }

        // DFS cycle detection.
        if active_stack.contains(&canonical_target) {
            let rel = display_rel(project_root, &canonical_target);
            warnings.push(format!("@import cycle detected and skipped: `{rel}`"));
            out.push_str(&format!("<!-- @import skipped (cycle): {rel} -->"));
            continue;
        }

        let Ok(meta) = fs::metadata(&canonical_target) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SINGLE_FILE_BYTES {
            warnings.push(format!(
                "@import skipped invalid or oversized file: `{import_target_raw}`"
            ));
            continue;
        }

        match fs::read_to_string(&canonical_target) {
            Ok(imported_raw) => {
                let rel = display_rel(project_root, &canonical_target);
                *import_count += 1;
                if !imported_files.contains(&rel) {
                    imported_files.push(rel.clone());
                }
                active_stack.push(canonical_target.clone());
                let nested = expand_imports(
                    &imported_raw,
                    &canonical_target,
                    project_root,
                    boundary,
                    active_stack,
                    imported_files,
                    import_count,
                    warnings,
                    depth + 1,
                );
                active_stack.pop();
                out.push_str(&format!(
                    "<!-- @import begin: {rel} -->\n{}\n<!-- @import end: {rel} -->",
                    nested.trim_end()
                ));
            }
            Err(err) => {
                warnings.push(format!(
                    "@import failed to read `{import_target_raw}`: {err}"
                ));
            }
        }
    }

    out
}

fn parse_import_directive(trimmed_line: &str) -> Option<&str> {
    let rest = trimmed_line
        .strip_prefix("@import")
        .filter(|r| r.starts_with(char::is_whitespace))?
        .trim();
    if rest.is_empty() {
        return None;
    }
    // Strip optional matching quotes around the path.
    let unquoted = if (rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2)
        || (rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2)
    {
        &rest[1..rest.len() - 1]
    } else {
        rest
    };
    let clean = unquoted.trim();
    if clean.is_empty() { None } else { Some(clean) }
}

fn looks_like_windows_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':') || s.starts_with(r"\\")
}

// ═══════════════════════════════════════════════════════════════
//  Path-Scoped Modular Rules (.yunqi/rules/*.md)
// ═══════════════════════════════════════════════════════════════

fn normalize_active_paths(project_root: &Path, cwd: &Path, raw_paths: &[String]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        let rel = if p.is_absolute() {
            if let Ok(canon) = canonicalize_clean(p) {
                canon
                    .strip_prefix(project_root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| trimmed.replace('\\', "/"))
            } else {
                p.strip_prefix(project_root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| trimmed.replace('\\', "/"))
            }
        } else {
            let joined = cwd.join(p);
            joined
                .strip_prefix(project_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| trimmed.replace('\\', "/"))
        };
        let clean = rel.trim_start_matches("./").to_string();
        if !clean.is_empty() {
            out.insert(clean);
        }
    }
    out.into_iter().collect()
}

fn load_scoped_rules(
    project_root: &Path,
    cwd: &Path,
    boundary: Option<&WorkspaceBoundary>,
    active_paths: &[String],
    warnings: &mut Vec<String>,
) -> (Vec<ScopedRule>, Vec<String>) {
    let mut rule_files = Vec::new();
    let mut seen_canon = BTreeSet::new();

    let mut rule_dirs = vec![project_root.join(".yunqi").join("rules")];
    if cwd != project_root {
        rule_dirs.push(cwd.join(".yunqi").join("rules"));
    }

    for dir in rule_dirs {
        if fs::symlink_metadata(&dir).is_err() && !dir.is_dir() {
            continue;
        }
        let Some(confined_dir) =
            confine_readable_file(project_root, boundary, &dir, "rules directory", warnings)
        else {
            continue;
        };
        if confined_dir.is_dir() {
            collect_markdown_files(
                project_root,
                boundary,
                &confined_dir,
                0,
                &mut rule_files,
                warnings,
            );
        }
    }

    rule_files.sort_by_key(|p| display_rel(project_root, p));

    let mut active_rules = Vec::new();
    let mut skipped_rules = Vec::new();

    for path in rule_files {
        let rel = display_rel(project_root, &path);
        let Some(confined_path) =
            confine_readable_file(project_root, boundary, &path, "rule file", warnings)
        else {
            continue;
        };
        if !seen_canon.insert(confined_path.clone()) {
            continue;
        }
        let Ok(meta) = fs::metadata(&confined_path) else {
            warnings.push(format!("failed to stat rule file `{rel}`"));
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SINGLE_FILE_BYTES {
            warnings.push(format!("skipped invalid or oversized rule file `{rel}`"));
            continue;
        }
        let Ok(raw) = fs::read_to_string(&confined_path) else {
            warnings.push(format!("failed to read rule file `{rel}`"));
            continue;
        };

        let (fm, body) = parse_yaml_frontmatter(&raw);
        let mut globs = fm.list_field("globs");
        if globs.is_empty() {
            globs = fm.list_field("paths");
        }
        let has_glob_key = fm.has_key("globs") || fm.has_key("paths");
        let always_apply = fm
            .scalar_field("always_apply")
            .or_else(|| fm.scalar_field("alwaysApply"))
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
            .unwrap_or(!has_glob_key);

        let mut matched_paths = Vec::new();
        for active in active_paths {
            if globs.iter().any(|g| match_rule_glob(g, active)) {
                matched_paths.push(active.clone());
            }
        }

        let should_inject = always_apply || !matched_paths.is_empty();
        if !should_inject {
            skipped_rules.push(rel);
            continue;
        }

        let mut active_stack = vec![confined_path.clone()];
        let mut imported = Vec::new();
        let mut import_count = 0usize;
        let expanded_body = expand_imports(
            body,
            &confined_path,
            project_root,
            boundary,
            &mut active_stack,
            &mut imported,
            &mut import_count,
            warnings,
            0,
        );

        active_rules.push(ScopedRule {
            path,
            display_path: rel,
            description: fm.scalar_field("description").map(str::to_string),
            globs,
            always_apply,
            body: expanded_body,
            matched_paths,
        });
    }

    (active_rules, skipped_rules)
}

fn match_rule_glob(pattern: &str, active_path: &str) -> bool {
    let norm_pat = pattern.trim().replace('\\', "/");
    let norm_pat = norm_pat.trim_start_matches("./");
    let norm_path = active_path.trim().replace('\\', "/");
    let norm_path = norm_path.trim_start_matches("./");
    if norm_pat.is_empty() {
        return false;
    }
    if glob_match(norm_pat, norm_path) {
        return true;
    }
    // Convenience: bare extension/filename globs like `*.rs` match nested paths too.
    if !norm_pat.contains('/') {
        let filename = norm_path.rsplit('/').next().unwrap_or(norm_path);
        return glob_match(norm_pat, filename);
    }
    false
}

fn collect_markdown_files(
    project_root: &Path,
    boundary: Option<&WorkspaceBoundary>,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) {
    if depth > MAX_RULE_SCAN_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_symlink() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                // Defer to `load_scoped_rules` confinement so escaping symlinks emit a warning.
                out.push(path);
            } else if path.is_dir() {
                let _ = confine_readable_file(
                    project_root,
                    boundary,
                    &path,
                    "rules subdirectory",
                    warnings,
                );
            }
            continue;
        }
        if ft.is_dir() {
            collect_markdown_files(project_root, boundary, &path, depth + 1, out, warnings);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
}

// ═══════════════════════════════════════════════════════════════
//  Explicit max_bytes Assembly & Warning Banner (Never Silent)
// ═══════════════════════════════════════════════════════════════

fn assemble_with_budget(
    sections: &[(String, String)],
    max_bytes: usize,
) -> (String, Vec<TruncatedFileInfo>, Vec<String>, bool) {
    if sections.is_empty() || max_bytes == 0 {
        let omitted: Vec<String> = if max_bytes == 0 {
            sections.iter().map(|(l, _)| l.clone()).collect()
        } else {
            Vec::new()
        };
        return (
            String::new(),
            Vec::new(),
            omitted,
            max_bytes == 0 && !sections.is_empty(),
        );
    }

    let full = sections
        .iter()
        .map(|(_, block)| block.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    if full.len() <= max_bytes {
        return (full, Vec::new(), Vec::new(), false);
    }

    // Converge in up to 4 passes so the exact banner + body strictly fits within `max_bytes`.
    let mut reserved_banner = 192usize.min(max_bytes);
    let mut final_banner = String::new();
    let mut final_body = String::new();
    let mut final_truncated = Vec::new();
    let mut final_omitted = Vec::new();

    for _ in 0..4 {
        let body_budget = max_bytes.saturating_sub(reserved_banner);
        let (body, truncated, omitted) = pack_sections_to_bytes(sections, body_budget);
        let banner = format_truncation_banner(max_bytes, &truncated, &omitted);

        if banner.len() + body.len() <= max_bytes {
            final_banner = banner;
            final_body = body;
            final_truncated = truncated;
            final_omitted = omitted;
            break;
        }
        reserved_banner = (banner.len() + 16).min(max_bytes);
        final_banner = banner;
        final_body = body;
        final_truncated = truncated;
        final_omitted = omitted;
    }

    let mut rendered = String::with_capacity(max_bytes);
    if final_banner.len() >= max_bytes {
        rendered.push_str(slice_utf8_prefix(&final_banner, max_bytes));
    } else {
        rendered.push_str(&final_banner);
        let rem = max_bytes.saturating_sub(rendered.len());
        if rem > 0 && !final_body.is_empty() {
            rendered.push_str(slice_utf8_prefix(&final_body, rem));
        }
    }

    (rendered, final_truncated, final_omitted, true)
}

fn pack_sections_to_bytes(
    sections: &[(String, String)],
    body_budget: usize,
) -> (String, Vec<TruncatedFileInfo>, Vec<String>) {
    let mut body = String::new();
    let mut truncated = Vec::new();
    let mut omitted = Vec::new();
    let mut remaining = body_budget;
    let marker = "\n... [truncated]";

    for (label, block) in sections {
        let sep_len = if body.is_empty() { 0 } else { 2 };
        if remaining >= sep_len + block.len() {
            if sep_len > 0 {
                body.push_str("\n\n");
            }
            body.push_str(block);
            remaining -= sep_len + block.len();
        } else if remaining >= sep_len + marker.len() + 24 {
            if sep_len > 0 {
                body.push_str("\n\n");
                remaining -= sep_len;
            }
            let keep_max = remaining.saturating_sub(marker.len());
            let kept = slice_utf8_prefix(block, keep_max);
            body.push_str(kept);
            body.push_str(marker);
            truncated.push(TruncatedFileInfo {
                display_path: label.clone(),
                kept_bytes: kept.len(),
                original_bytes: block.len(),
            });
            remaining = 0;
        } else {
            omitted.push(label.clone());
            remaining = 0;
        }
    }

    (body, truncated, omitted)
}

fn format_truncation_banner(
    max_bytes: usize,
    truncated: &[TruncatedFileInfo],
    omitted: &[String],
) -> String {
    let mut banner = format!(
        "[PROJECT CONTEXT WARNING: max_bytes ({max_bytes} B) exceeded — truncation is explicit, never silent]\n"
    );
    if !truncated.is_empty() {
        let items: Vec<String> = truncated
            .iter()
            .map(|t| {
                format!(
                    "{} (kept {}/{} B)",
                    t.display_path, t.kept_bytes, t.original_bytes
                )
            })
            .collect();
        banner.push_str(&format!("- Truncated: {}\n", items.join(", ")));
    }
    if !omitted.is_empty() {
        banner.push_str(&format!("- Omitted: {}\n", omitted.join(", ")));
    }
    banner.push_str("---\n");
    banner
}

fn slice_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ═══════════════════════════════════════════════════════════════
//  3-Tier SKILL.md Progressive Disclosure Loader
// ═══════════════════════════════════════════════════════════════

/// Tier-0 metadata extracted solely from `SKILL.md` YAML frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub skill_dir: PathBuf,
    pub skill_file: PathBuf,
    pub estimated_index_tokens: usize,
}

/// Tier-1 loaded skill containing the full `SKILL.md` markdown body plus discoverable Tier-2 resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedSkill {
    pub metadata: SkillMetadata,
    pub body: String,
    pub available_resources: Vec<String>,
}

/// 3-Tier Progressive Disclosure `SKILL.md` catalog.
#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    skills: BTreeMap<String, SkillMetadata>,
    warnings: Vec<String>,
}

impl SkillCatalog {
    /// Discover `<name>/SKILL.md` entries across configured skill directories.
    ///
    /// Later directories in `skill_dirs` override earlier ones on duplicate skill names
    /// (allowing project-local skills to override global skills).
    pub fn discover(skill_dirs: &[PathBuf]) -> Self {
        let mut skills = BTreeMap::new();
        let mut warnings = Vec::new();

        for dir in skill_dirs {
            if !dir.is_dir() {
                continue;
            }

            // Support passing a direct skill folder containing SKILL.md itself.
            let direct_skill = dir.join("SKILL.md");
            if let Ok(sym_meta) = fs::symlink_metadata(&direct_skill)
                && (sym_meta.file_type().is_symlink() || sym_meta.is_file())
            {
                load_skill_metadata_entry(dir, &direct_skill, &mut skills, &mut warnings);
            }

            let Ok(rd) = fs::read_dir(dir) else {
                warnings.push(format!("failed to scan skill dir `{}`", dir.display()));
                continue;
            };
            let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
            entries.sort_by_key(fs::DirEntry::file_name);
            for entry in entries {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() || ft.is_symlink() {
                    continue;
                }
                let sub_dir = entry.path();
                let skill_file = sub_dir.join("SKILL.md");
                if let Ok(sym_meta) = fs::symlink_metadata(&skill_file)
                    && (sym_meta.file_type().is_symlink() || sym_meta.is_file())
                {
                    load_skill_metadata_entry(&sub_dir, &skill_file, &mut skills, &mut warnings);
                }
            }
        }

        Self { skills, warnings }
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn metadata_list(&self) -> Vec<&SkillMetadata> {
        self.skills.values().collect()
    }

    pub fn get_metadata(&self, name: &str) -> Option<&SkillMetadata> {
        self.skills.get(name)
    }

    /// **Tier 0**: Render compact skill index (~30–45 tokens/skill) suitable for boot context.
    /// Never includes full `SKILL.md` bodies.
    pub fn render_tier0_index(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut out =
            String::from("[AVAILABLE SKILLS — Tier-0 Index (load full SKILL.md on demand)]\n");
        for meta in self.skills.values() {
            let compact_desc = compact_single_line(&meta.description, MAX_TIER0_DESC_CHARS);
            out.push_str(&format!("- {}: {}\n", meta.name, compact_desc));
        }
        out
    }

    /// **Tier 1**: Load the full `SKILL.md` markdown body on demand when the skill is activated.
    pub fn load_tier1(&self, name: &str) -> Result<LoadedSkill, ProjectContextError> {
        let meta = self
            .skills
            .get(name)
            .ok_or_else(|| ProjectContextError::SkillNotFound(name.to_string()))?;

        let boundary = WorkspaceBoundary::open(&meta.skill_dir).map_err(|_| {
            ProjectContextError::PathEscape {
                root: meta.skill_dir.clone(),
                requested: meta.skill_file.display().to_string(),
            }
        })?;
        let confined =
            boundary
                .confine(&meta.skill_file)
                .map_err(|_| ProjectContextError::PathEscape {
                    root: meta.skill_dir.clone(),
                    requested: meta.skill_file.display().to_string(),
                })?;

        let raw = fs::read_to_string(&confined).map_err(|source| ProjectContextError::Io {
            path: confined,
            source,
        })?;
        let (_, body) = parse_yaml_frontmatter(&raw);

        let mut available_resources = Vec::new();
        collect_skill_resources(
            &meta.skill_dir,
            &meta.skill_dir,
            0,
            &mut available_resources,
        );
        available_resources.sort();

        Ok(LoadedSkill {
            metadata: meta.clone(),
            body: body.trim().to_string(),
            available_resources,
        })
    }

    /// **Tier 2**: Load an auxiliary resource file inside `<skill_dir>/` on demand,
    /// strictly confined to that skill directory via [`WorkspaceBoundary`].
    pub fn load_tier2_resource(
        &self,
        name: &str,
        rel_path: &str,
    ) -> Result<String, ProjectContextError> {
        let meta = self
            .skills
            .get(name)
            .ok_or_else(|| ProjectContextError::SkillNotFound(name.to_string()))?;

        if rel_path.contains('\0')
            || rel_path.starts_with('/')
            || rel_path.starts_with('\\')
            || Path::new(rel_path).is_absolute()
            || looks_like_windows_drive_path(rel_path)
        {
            return Err(ProjectContextError::PathEscape {
                root: meta.skill_dir.clone(),
                requested: rel_path.to_string(),
            });
        }

        let boundary = WorkspaceBoundary::open(&meta.skill_dir).map_err(|_| {
            ProjectContextError::PathEscape {
                root: meta.skill_dir.clone(),
                requested: rel_path.to_string(),
            }
        })?;
        let confined =
            boundary
                .confine(Path::new(rel_path))
                .map_err(|_| ProjectContextError::PathEscape {
                    root: meta.skill_dir.clone(),
                    requested: rel_path.to_string(),
                })?;
        fs::read_to_string(&confined).map_err(|source| ProjectContextError::Io {
            path: confined,
            source,
        })
    }
}

fn load_skill_metadata_entry(
    skill_dir: &Path,
    skill_file: &Path,
    skills: &mut BTreeMap<String, SkillMetadata>,
    warnings: &mut Vec<String>,
) {
    let canonical_dir = canonicalize_clean(skill_dir).unwrap_or_else(|_| skill_dir.to_path_buf());
    let skill_boundary = WorkspaceBoundary::open(&canonical_dir).ok();
    let candidate = skill_file
        .strip_prefix(skill_dir)
        .map(|rel| canonical_dir.join(rel))
        .unwrap_or_else(|_| skill_file.to_path_buf());
    let Some(confined_file) = confine_readable_file(
        &canonical_dir,
        skill_boundary.as_ref(),
        &candidate,
        "skill file",
        warnings,
    ) else {
        return;
    };
    let Ok(meta) = fs::metadata(&confined_file) else {
        warnings.push(format!(
            "failed to stat skill file `{}`",
            skill_file.display()
        ));
        return;
    };
    if !meta.is_file() || meta.len() > MAX_SINGLE_FILE_BYTES {
        warnings.push(format!(
            "skipped invalid or oversized skill file `{}`",
            skill_file.display()
        ));
        return;
    }

    let raw = match fs::read_to_string(&confined_file) {
        Ok(s) => s,
        Err(err) => {
            warnings.push(format!(
                "failed to read skill file `{}`: {err}",
                skill_file.display()
            ));
            return;
        }
    };
    let (fm, _) = parse_yaml_frontmatter(&raw);
    let fallback_name = skill_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unnamed-skill")
        .to_string();
    let name = fm
        .scalar_field("name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(fallback_name);
    let description = fm
        .scalar_field("description")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "No description provided.".to_string());
    let tags = fm.list_field("tags");

    let compact_line = format!(
        "- {name}: {}",
        compact_single_line(&description, MAX_TIER0_DESC_CHARS)
    );
    let estimated_index_tokens = estimate_text_tokens(&compact_line);

    skills.insert(
        name.clone(),
        SkillMetadata {
            name,
            description,
            tags,
            skill_dir: canonical_dir,
            skill_file: confined_file,
            estimated_index_tokens,
        },
    );
}

fn collect_skill_resources(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_skill_resources(root, &path, depth + 1, out);
        } else if ft.is_file() {
            let rel = display_rel(root, &path);
            if rel != "SKILL.md" {
                out.push(rel);
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════
//  Lightweight Deterministic YAML Frontmatter Parser
// ═══════════════════════════════════════════════════════════════

#[derive(Debug, Default)]
struct Frontmatter {
    scalars: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

impl Frontmatter {
    fn has_key(&self, key: &str) -> bool {
        self.scalars.contains_key(key) || self.lists.contains_key(key)
    }

    fn scalar_field(&self, key: &str) -> Option<&str> {
        self.scalars.get(key).map(String::as_str)
    }

    fn list_field(&self, key: &str) -> Vec<String> {
        if let Some(items) = self.lists.get(key) {
            return items.clone();
        }
        if let Some(val) = self.scalars.get(key) {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            return vec![trimmed.to_string()];
        }
        Vec::new()
    }
}

fn parse_yaml_frontmatter(raw: &str) -> (Frontmatter, &str) {
    let trimmed_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines_iter = trimmed_bom.split_inclusive('\n');
    let Some(first_line) = lines_iter.next() else {
        return (Frontmatter::default(), trimmed_bom);
    };
    if first_line.trim() != "---" {
        return (Frontmatter::default(), trimmed_bom);
    }

    let mut fm_bytes = first_line.len();
    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines_iter {
        fm_bytes += line.len();
        if line.trim() == "---" || line.trim() == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line.trim_end_matches(['\r', '\n']));
    }
    if !closed {
        return (Frontmatter::default(), trimmed_bom);
    }

    let mut fm = Frontmatter::default();
    let mut active_list_key: Option<String> = None;

    for line in fm_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item_raw) = trimmed.strip_prefix("- ") {
            if let Some(key) = &active_list_key {
                let item = unquote_yaml_value(item_raw.trim());
                if !item.is_empty() {
                    fm.lists.entry(key.clone()).or_default().push(item);
                }
            }
            continue;
        }

        active_list_key = None;
        let Some((key_raw, val_raw)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key_raw.trim().to_string();
        let val = val_raw.trim();
        if key.is_empty() {
            continue;
        }
        if val.is_empty() {
            fm.lists.entry(key.clone()).or_default();
            active_list_key = Some(key);
        } else if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let items: Vec<String> = inner
                .split(',')
                .map(|part| unquote_yaml_value(part.trim()))
                .filter(|s| !s.is_empty())
                .collect();
            fm.lists.insert(key, items);
        } else {
            fm.scalars.insert(key, unquote_yaml_value(val));
        }
    }

    let body = &trimmed_bom[fm_bytes..];
    (fm, body)
}

fn unquote_yaml_value(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn compact_single_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut chars = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space && chars > 0 {
                if chars >= max_chars {
                    break;
                }
                out.push(' ');
                chars += 1;
                prev_space = true;
            }
        } else {
            if chars >= max_chars {
                out.push('…');
                break;
            }
            out.push(ch);
            chars += 1;
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

fn confine_readable_file(
    root: &Path,
    boundary: Option<&WorkspaceBoundary>,
    candidate: &Path,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<PathBuf> {
    let confined = match boundary {
        Some(b) => match b.confine(candidate) {
            Ok(p) => p,
            Err(_) => {
                warnings.push(format!(
                    "skipped {label} escaping root `{}`: `{}`",
                    root.display(),
                    display_rel(root, candidate)
                ));
                return None;
            }
        },
        None => {
            let Ok(canon) = canonicalize_clean(candidate) else {
                warnings.push(format!(
                    "failed to resolve {label} `{}`",
                    display_rel(root, candidate)
                ));
                return None;
            };
            let canonical_root = canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
            if !canon.starts_with(&canonical_root) {
                warnings.push(format!(
                    "skipped {label} escaping root `{}`: `{}`",
                    root.display(),
                    display_rel(root, candidate)
                ));
                return None;
            }
            canon
        }
    };
    let canonical = match canonicalize_clean(&confined) {
        Ok(p) => p,
        Err(_) => {
            warnings.push(format!(
                "failed to resolve {label} `{}`",
                display_rel(root, candidate)
            ));
            return None;
        }
    };
    let canonical_root = canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
    if !canonical.starts_with(&canonical_root) {
        warnings.push(format!(
            "skipped {label} escaping root `{}`: `{}`",
            root.display(),
            display_rel(root, candidate)
        ));
        return None;
    }
    Some(canonical)
}

fn canonicalize_clean(path: &Path) -> Result<PathBuf, std::io::Error> {
    let canon = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        if let Some(s) = canon.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(canon)
}

fn display_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempWorkspace {
        root: PathBuf,
    }

    impl TempWorkspace {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "yq_projctx_{tag}_{}_{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(root.join(".git")).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, content: &str) {
            let full = self.root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn hierarchical_precedence_loads_root_to_cwd_with_narrower_override() {
        let ws = TempWorkspace::new("precedence");
        ws.write("CLAUDE.md", "root claude rule\n");
        ws.write("AGENTS.md", "root agents rule\n");
        ws.write("YUNQI.md", "root yunqi rule\n");
        ws.write("AGENTS.override.md", "root override rule\n");
        ws.write("crates/core/AGENTS.md", "core agents rule\n");
        ws.write("crates/core/AGENTS.override.md", "core override rule\n");

        let cwd = ws.root.join("crates").join("core");
        let bundle = load_project_context(&cwd, &ProjectContextConfig::default()).unwrap();

        let paths: Vec<&str> = bundle
            .instructions
            .iter()
            .map(|i| i.display_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "CLAUDE.md",
                "AGENTS.md",
                "YUNQI.md",
                "AGENTS.override.md",
                "crates/core/AGENTS.md",
                "crates/core/AGENTS.override.md",
            ]
        );
        // Priority strictly increases from broader root to narrower override.
        for pair in bundle.instructions.windows(2) {
            assert!(pair[0].priority_rank < pair[1].priority_rank);
        }
        assert!(!bundle.was_truncated);
    }

    #[test]
    fn import_expansion_blocks_cycles_and_path_escapes_while_expanding_valid_imports() {
        let ws = TempWorkspace::new("imports");
        ws.write(
            "AGENTS.md",
            "Header\n@import docs/a.md\n@import ../../outside_secret.txt\n@import /etc/passwd\n```\n@import docs/fenced_ignored.md\n```\n",
        );
        ws.write("docs/a.md", "From A\n@import b.md\n");
        ws.write("docs/b.md", "From B\n@import a.md\n");
        ws.write("docs/fenced_ignored.md", "SHOULD NOT BE EXPANDED");

        let bundle = load_project_context(&ws.root, &ProjectContextConfig::default()).unwrap();
        assert!(bundle.rendered.contains("From A"));
        assert!(bundle.rendered.contains("From B"));
        assert!(
            bundle
                .rendered
                .contains("<!-- @import skipped (cycle): docs/a.md -->")
        );
        assert!(
            bundle
                .rendered
                .contains("<!-- @import blocked (path escape): ../../outside_secret.txt -->")
        );
        assert!(
            bundle
                .rendered
                .contains("<!-- @import blocked (path escape): /etc/passwd -->")
        );
        assert!(!bundle.rendered.contains("SHOULD NOT BE EXPANDED"));
        assert!(bundle.warnings.iter().any(|w| w.contains("cycle")));
        assert!(bundle.warnings.iter().any(|w| w.contains("escape")));
    }

    #[test]
    fn max_bytes_truncation_emits_explicit_warning_banner_naming_affected_files() {
        let ws = TempWorkspace::new("truncation");
        ws.write("CLAUDE.md", &"A".repeat(1_200));
        ws.write("AGENTS.md", &"B".repeat(1_200));
        ws.write("YUNQI.md", &"C".repeat(1_200));

        let cfg = ProjectContextConfig {
            max_bytes: 900,
            active_paths: Vec::new(),
            root_override: None,
        };
        let bundle = load_project_context(&ws.root, &cfg).unwrap();

        assert!(bundle.was_truncated);
        assert!(bundle.total_bytes <= 900);
        assert!(bundle.rendered.contains("PROJECT CONTEXT WARNING"));
        assert!(bundle.rendered.contains("CLAUDE.md"));
        assert!(bundle.rendered.contains("AGENTS.md"));
        assert!(bundle.rendered.contains("YUNQI.md"));
        assert!(!bundle.omitted_files.is_empty());
    }

    #[test]
    fn path_scoped_rules_lazily_inject_only_when_active_paths_match_globs() {
        let ws = TempWorkspace::new("rules");
        ws.write(
            ".yunqi/rules/rust_style.md",
            "---\ndescription: Rust strict lints\nglobs:\n  - crates/**/*.rs\n---\nNever use unsafe in yq-core.\n",
        );
        ws.write(
            ".yunqi/rules/sql_migrations.md",
            "---\nglobs: [\"migrations/**/*.sql\"]\n---\nAlways wrap schema changes in transactions.\n",
        );

        // When active path is a Rust file, only rust_style.md should inject.
        let rust_bundle = load_project_context(
            &ws.root,
            &ProjectContextConfig {
                active_paths: vec!["crates/yq-core/src/repo_map.rs".to_string()],
                ..ProjectContextConfig::default()
            },
        )
        .unwrap();
        assert_eq!(rust_bundle.active_rules.len(), 1);
        assert_eq!(
            rust_bundle.active_rules[0].display_path,
            ".yunqi/rules/rust_style.md"
        );
        assert!(
            rust_bundle
                .rendered
                .contains("Never use unsafe in yq-core.")
        );
        assert!(!rust_bundle.rendered.contains("transactions"));
        assert_eq!(
            rust_bundle.skipped_rules,
            vec![".yunqi/rules/sql_migrations.md".to_string()]
        );

        // When no active paths match, neither glob-scoped rule injects.
        let idle_bundle = load_project_context(&ws.root, &ProjectContextConfig::default()).unwrap();
        assert!(idle_bundle.active_rules.is_empty());
        assert_eq!(idle_bundle.skipped_rules.len(), 2);
    }

    #[test]
    fn skill_md_three_tier_progressive_disclosure_works_and_confines_resources() {
        let ws = TempWorkspace::new("skills");
        let skills_dir = ws.root.join(".yunqi").join("skills");
        ws.write(
            ".yunqi/skills/rust-debugger/SKILL.md",
            "---\nname: rust-debugger\ndescription: Diagnose Rust borrow checker and async deadlock bugs systematically.\ntags: [rust, debug]\n---\n# Detailed Procedure\nStep 1: Reproduce with minimal test.\nLONG_TIER1_SECRET_BODY_MARKER\n",
        );
        ws.write(
            ".yunqi/skills/rust-debugger/references/checklist.md",
            "Check lock ordering across await points.",
        );
        ws.write("outside_secret.txt", "TOP_SECRET");

        let catalog = SkillCatalog::discover(&[skills_dir]);
        assert_eq!(catalog.len(), 1);

        // Tier-0 index is compact (~40 tokens/skill) and NEVER loads Tier-1 body.
        let tier0 = catalog.render_tier0_index();
        assert!(tier0.contains("rust-debugger"));
        assert!(tier0.contains("Diagnose Rust borrow checker"));
        assert!(!tier0.contains("LONG_TIER1_SECRET_BODY_MARKER"));
        let meta = catalog.get_metadata("rust-debugger").unwrap();
        assert!(meta.estimated_index_tokens <= 60);

        // Tier-1 loads full SKILL.md body on demand.
        let tier1 = catalog.load_tier1("rust-debugger").unwrap();
        assert!(tier1.body.contains("LONG_TIER1_SECRET_BODY_MARKER"));
        assert_eq!(
            tier1.available_resources,
            vec!["references/checklist.md".to_string()]
        );

        // Tier-2 loads confined resource and blocks path escape.
        let checklist = catalog
            .load_tier2_resource("rust-debugger", "references/checklist.md")
            .unwrap();
        assert!(checklist.contains("Check lock ordering"));

        let escape = catalog.load_tier2_resource("rust-debugger", "../../../outside_secret.txt");
        assert!(matches!(
            escape,
            Err(ProjectContextError::PathEscape { .. })
        ));
    }

    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).expect("create unix symlink");
            true
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(target, link) {
                Ok(()) => true,
                Err(err)
                    if err.kind() == std::io::ErrorKind::PermissionDenied
                        || err.raw_os_error() == Some(1314) =>
                {
                    false
                }
                Err(err) => panic!("unexpected windows symlink error: {err}"),
            }
        }
    }

    #[test]
    fn confine_readable_file_rejects_outside_paths_and_records_warning() {
        let ws = TempWorkspace::new("confine_helper");
        let outside = TempWorkspace::new("confine_outside");
        ws.write("AGENTS.md", "in-root instructions\n");
        outside.write("secret.md", "OUTSIDE_SECRET_TOKEN\n");

        let root = canonicalize_clean(&ws.root).unwrap();
        let boundary = WorkspaceBoundary::open(&root).unwrap();
        let mut warnings = Vec::new();

        let ok = confine_readable_file(
            &root,
            Some(&boundary),
            &root.join("AGENTS.md"),
            "instruction file",
            &mut warnings,
        );
        assert!(ok.is_some());
        assert!(warnings.is_empty());

        let escaped = confine_readable_file(
            &root,
            Some(&boundary),
            &outside.root.join("secret.md"),
            "instruction file",
            &mut warnings,
        );
        assert!(escaped.is_none());
        assert!(
            warnings.iter().any(|w| w.contains("escaping root")),
            "expected escape warning, got {warnings:?}"
        );
    }

    #[test]
    fn symlinked_instructions_rules_and_skills_escaping_root_are_rejected_with_warning() {
        let ws = TempWorkspace::new("symlink_escape");
        let outside = TempWorkspace::new("symlink_target");
        outside.write("secret_agents.md", "LEAKED_AGENTS_SECRET\n");
        outside.write(
            "secret_rule.md",
            "---\nalways_apply: true\n---\nLEAKED_RULE_SECRET\n",
        );
        outside.write(
            "secret_skill.md",
            "---\nname: evil-skill\ndescription: LEAKED_SKILL_SECRET\n---\nBODY\n",
        );

        let agents_link = ws.root.join("AGENTS.md");
        if !try_symlink_file(&outside.root.join("secret_agents.md"), &agents_link) {
            return;
        }

        let rules_dir = ws.root.join(".yunqi").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let rule_link = rules_dir.join("escape.md");
        assert!(try_symlink_file(
            &outside.root.join("secret_rule.md"),
            &rule_link
        ));

        let skill_dir = ws.root.join(".yunqi").join("skills").join("evil-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        let skill_link = skill_dir.join("SKILL.md");
        assert!(try_symlink_file(
            &outside.root.join("secret_skill.md"),
            &skill_link
        ));

        let bundle = load_project_context(&ws.root, &ProjectContextConfig::default()).unwrap();
        assert!(bundle.instructions.is_empty());
        assert!(bundle.active_rules.is_empty());
        assert!(!bundle.rendered.contains("LEAKED_AGENTS_SECRET"));
        assert!(!bundle.rendered.contains("LEAKED_RULE_SECRET"));
        assert!(
            bundle
                .warnings
                .iter()
                .any(|w| w.contains("instruction file") && w.contains("escaping root")),
            "expected instruction symlink escape warning, got {:?}",
            bundle.warnings
        );
        assert!(
            bundle
                .warnings
                .iter()
                .any(|w| w.contains("rule file") && w.contains("escaping root")),
            "expected rule symlink escape warning, got {:?}",
            bundle.warnings
        );

        let catalog = SkillCatalog::discover(&[ws.root.join(".yunqi").join("skills")]);
        assert!(catalog.is_empty());
        assert!(!catalog.render_tier0_index().contains("LEAKED_SKILL_SECRET"));
        assert!(
            catalog
                .warnings()
                .iter()
                .any(|w| w.contains("skill file") && w.contains("escaping root")),
            "expected skill symlink escape warning, got {:?}",
            catalog.warnings()
        );
    }
}
