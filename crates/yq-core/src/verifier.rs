// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 结构化诊断验证引擎与多候选补丁竞速锦标赛（Structured Diagnostic Verifier & Multi-Candidate Patch Tournament）。
//!
//! ## 核心能力
//! 1. **项目工具链自动探测（[`detect_project_toolchain`]）**：
//!    识别 `Cargo.toml`（Rust）、`package.json`（Node/npm/pnpm/yarn）、`pyproject.toml`/`pytest.ini`/`setup.py`
//!    （Python/pytest）、`go.mod`（Go）、`Makefile`（Make），给出推荐的快速检查、全量测试与 lint 命令；
//! 2. **多语言结构化诊断解析与极致压缩（[`parse_diagnostics`] / [`render_compact_diagnostics`]）**：
//!    将 Rust、TypeScript/ESLint、Python/pytest、Go 的数百行原始编译/测试日志解析为带 `file:line:col`、
//!    错误码与严重级别的 [`StructuredDiagnostic`]，并压缩为 LLM 可直接行动的紧凑定位摘要；
//! 3. **多候选补丁隔离竞速锦标赛（[`PatchTournament`]）**：
//!    - 每个候选在独立临时沙箱（自动跳过 `.git` / `target` / `node_modules` 等目录并在 RAII Drop 时彻底清理）中
//!      通过 [`crate::apply_patch::apply_patch_with_options`]（默认 [`MatchPolicy::HybridIndentRecovery`]）应用补丁；
//!    - **防作弊取消资格门禁（Anti-Reward-Hacking Disqualification Gate）**：结合
//!      [`crate::harness::detect_test_weakening`] 扫描每个新增 `+` 行与 hunk，凡注入 `#[ignore]`、
//!      `assert!(true)`、`pytest.mark.skip`、注释断言或删除测试文件的候选即使退出码为 0 也立即取消资格；
//!    - **多目标确定性评分与奥卡姆剃刀平局裁决**：主门禁（真通过且未作弊）→ 最少错误与失败 → 最少警告 →
//!      最小 diff 改动量（`lines_changed`）；
//! 4. **统一工具协议（[`VerifyTool`]）**：实现 [`crate::tools::Tool`]（`name = "verify"`，编译期静态 Schema），
//!    对外暴露 `detect`、`parse_diagnostics`、`tournament` 三个动作。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::apply_patch::{
    MatchPolicy, PatchError, PatchLine, PatchOp, apply_patch_with_options, parse_patch,
};
use crate::error::ToolError;
use crate::harness::detect_test_weakening;
use crate::text::truncate_ellipsis;
use crate::tools::{Tool, ToolDefinition, WorkspaceBoundary, resolve_tool_path};

/// `verify` 工具名（snake_case，固定区稳定）。
pub const VERIFY_TOOL_NAME: &str = "verify";

/// `verify` 工具静态描述（编译期字面量，直接进固定区）。
pub const VERIFY_TOOL_DESCRIPTION: &str = "结构化验证与多候选补丁竞速工具：\
· action=detect：自动探测项目工具链（Rust/Node/Python/Go/Make）及推荐检查/测试命令；\
· action=parse_diagnostics：解析 Rust/TypeScript/ESLint/Python/Go 编译与测试日志，压缩为带 file:line 的紧凑诊断摘要；\
· action=tournament：在独立临时沙箱中对多个候选 Codex 补丁执行防作弊门禁审计、验证与多目标奥卡姆剃刀竞速选优。";

/// `verify` 工具参数 JSON Schema —— 编译期字面量，键序严格确定，直接进固定区。
pub const VERIFY_TOOL_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["detect","parse_diagnostics","tournament"],"description":"操作类型：detect=自动探测项目工具链；parse_diagnostics=解析并压缩编译/测试报错；tournament=多候选补丁沙箱竞速选优"},"path":{"type":"string","description":"工作区根目录路径（detect 与 tournament 可选，默认当前工作区根目录）"},"raw_output":{"type":"string","description":"action=parse_diagnostics 必填：原始编译器或测试输出文本"},"max_items":{"type":"integer","minimum":1,"maximum":100,"description":"action=parse_diagnostics 可选：最多展示的结构化诊断条数（默认 20）"},"command":{"type":"string","description":"action=tournament 可选：在沙箱内执行的验证命令（未提供时自动探测工具链测试命令；若已注入自定义 VerificationHook 则优先使用 hook）"},"timeout_secs":{"type":"integer","minimum":1,"maximum":600,"description":"action=tournament 可选：单候选验证超时秒数（默认 120）"},"candidates":{"type":"array","description":"action=tournament 必填：参与竞速的候选 Codex 补丁列表","items":{"type":"object","properties":{"id":{"type":"string","description":"候选唯一标识"},"rationale":{"type":"string","description":"修复思路简述"},"patch_text":{"type":"string","description":"Codex 格式补丁文本（*** Begin Patch ... *** End Patch）"}},"required":["id","patch_text"]}}},"required":["action"]}"#;

/// 紧凑诊断渲染默认最大条数。
pub const DEFAULT_MAX_COMPACT_DIAGNOSTICS: usize = 20;

/// 命令验证默认超时秒数。
pub const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 120;

/// 命令验证最大超时秒数。
pub const MAX_VERIFY_TIMEOUT_SECS: u64 = 600;

/// 单次锦标赛允许提交的最大候选补丁数。
pub const MAX_TOURNAMENT_CANDIDATES: usize = 16;

const MAX_SANDBOX_COPY_DEPTH: usize = 64;
const MAX_DIAGNOSTIC_MESSAGE_CHARS: usize = 220;
const DEFAULT_RAW_OUTPUT_PREVIEW_CHARS: usize = 600;

const SANDBOX_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".hg",
    ".svn",
    ".next",
    ".nuxt",
    ".yq-verifier-sandboxes",
];

// ── 1. 项目工具链自动探测 ─────────────────────────────────────────

/// 探测到的项目构建/测试工具链类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolchainKind {
    RustCargo,
    NodeNpm,
    PythonPytest,
    GoMod,
    Make,
    Unknown,
}

impl ToolchainKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RustCargo => "rust_cargo",
            Self::NodeNpm => "node_npm",
            Self::PythonPytest => "python_pytest",
            Self::GoMod => "go_mod",
            Self::Make => "make",
            Self::Unknown => "unknown",
        }
    }
}

/// 项目工具链探测结果及推荐验证命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectToolchain {
    pub kind: ToolchainKind,
    pub marker_file: Option<String>,
    pub fast_check_command: Option<String>,
    pub full_test_command: Option<String>,
    pub lint_command: Option<String>,
}

impl ProjectToolchain {
    /// 渲染简洁的文本摘要供模型或日志阅读。
    pub fn render_summary(&self) -> String {
        let marker = self.marker_file.as_deref().unwrap_or("none");
        let fast = self.fast_check_command.as_deref().unwrap_or("none");
        let full = self.full_test_command.as_deref().unwrap_or("none");
        let lint = self.lint_command.as_deref().unwrap_or("none");
        format!(
            "Toolchain: {} (marker: {marker})\n  fast_check: {fast}\n  full_test:  {full}\n  lint:       {lint}",
            self.kind.as_str()
        )
    }
}

/// 按标准工程标记文件自动探测项目工具链与推荐的快速检查 / 全量测试命令。
pub fn detect_project_toolchain(root: &Path) -> ProjectToolchain {
    if root.join("Cargo.toml").is_file() {
        return ProjectToolchain {
            kind: ToolchainKind::RustCargo,
            marker_file: Some("Cargo.toml".to_string()),
            fast_check_command: Some("cargo check --all-targets".to_string()),
            full_test_command: Some("cargo test".to_string()),
            lint_command: Some("cargo clippy --all-targets -- -D warnings".to_string()),
        };
    }

    if root.join("package.json").is_file() {
        let runner = if root.join("pnpm-lock.yaml").is_file() {
            "pnpm"
        } else if root.join("yarn.lock").is_file() {
            "yarn"
        } else {
            "npm"
        };

        let has_tsconfig = root.join("tsconfig.json").is_file();
        let has_typecheck_script = package_json_has_script(root, "typecheck");
        let has_lint_script = package_json_has_script(root, "lint");

        let fast_check_command = if has_typecheck_script {
            Some(format!("{runner} run typecheck"))
        } else if has_tsconfig {
            Some("npx tsc --noEmit".to_string())
        } else if has_lint_script {
            Some(format!("{runner} run lint"))
        } else {
            Some(format!("{runner} test"))
        };

        let lint_command = if has_lint_script {
            Some(format!("{runner} run lint"))
        } else {
            Some("npx eslint .".to_string())
        };

        return ProjectToolchain {
            kind: ToolchainKind::NodeNpm,
            marker_file: Some("package.json".to_string()),
            fast_check_command,
            full_test_command: Some(format!("{runner} test")),
            lint_command,
        };
    }

    for marker in ["pyproject.toml", "pytest.ini", "setup.py"] {
        if root.join(marker).is_file() {
            return ProjectToolchain {
                kind: ToolchainKind::PythonPytest,
                marker_file: Some(marker.to_string()),
                fast_check_command: Some("pytest -q -x".to_string()),
                full_test_command: Some("pytest".to_string()),
                lint_command: Some("ruff check .".to_string()),
            };
        }
    }

    if root.join("go.mod").is_file() {
        return ProjectToolchain {
            kind: ToolchainKind::GoMod,
            marker_file: Some("go.mod".to_string()),
            fast_check_command: Some("go vet ./...".to_string()),
            full_test_command: Some("go test ./...".to_string()),
            lint_command: Some("go vet ./...".to_string()),
        };
    }

    for marker in ["Makefile", "GNUmakefile"] {
        if root.join(marker).is_file() {
            return ProjectToolchain {
                kind: ToolchainKind::Make,
                marker_file: Some(marker.to_string()),
                fast_check_command: Some("make check".to_string()),
                full_test_command: Some("make test".to_string()),
                lint_command: None,
            };
        }
    }

    ProjectToolchain {
        kind: ToolchainKind::Unknown,
        marker_file: None,
        fast_check_command: None,
        full_test_command: None,
        lint_command: None,
    }
}

fn package_json_has_script(root: &Path, script_name: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(root.join("package.json")) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    parsed
        .get("scripts")
        .and_then(Value::as_object)
        .is_some_and(|scripts| scripts.contains_key(script_name))
}

// ── 2. 多语言结构化诊断解析器与紧凑渲染器 ────────────────────────

/// 诊断严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    TestFailure,
}

impl DiagnosticSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::TestFailure => "test_failure",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::TestFailure => "FAIL",
            Self::Warning => "WARN",
        }
    }

    /// 展示排序优先级：编译/运行时错误 > 测试失败 > 警告。
    pub fn priority(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::TestFailure => 1,
            Self::Warning => 2,
        }
    }
}

/// 单条结构化编译/静态检查/测试失败诊断。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StructuredDiagnostic {
    pub file: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub message: String,
}

impl StructuredDiagnostic {
    /// 格式化文件与行列定位指针（如 `src/foo.rs:42:13`）。
    pub fn location_label(&self) -> Option<String> {
        let file = self.file.as_deref()?;
        match (self.line, self.column) {
            (Some(line), Some(col)) => Some(format!("{file}:{line}:{col}")),
            (Some(line), None) => Some(format!("{file}:{line}")),
            (None, _) => Some(file.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
struct PyTracebackFrame {
    file: String,
    line: usize,
    func: Option<String>,
}

struct PyShortLoc {
    file: String,
    line: usize,
    code: String,
    message: String,
    consumed: bool,
}

fn strip_ansi(input: &str) -> Cow<'_, str> {
    if !input.contains('\x1b') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for esc_ch in chars.by_ref() {
                if ('@'..='~').contains(&esc_ch) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn re_rust_header() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(error|warning)(?:\[([A-Za-z0-9_:-]+)\])?:\s*(.+)$")
            .expect("valid static rust header regex")
    })
}

fn re_rust_loc_col() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*-->\s+(.+):(\d+):(\d+)\s*$").expect("valid static rust loc col regex")
    })
}

fn re_rust_loc_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*-->\s+(.+):(\d+)\s*$").expect("valid static rust loc line regex")
    })
}

fn re_rust_test_fail() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^test\s+(\S+)(?:\s+-\s+should panic)?\s+\.\.\.\s+FAILED\s*$")
            .expect("valid static rust test fail regex")
    })
}

fn re_rust_panic_new() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^thread '([^']+)' panicked at ([^']+):(\d+):(\d+):\s*$")
            .expect("valid static rust panic new regex")
    })
}

fn re_rust_panic_old() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^thread '([^']+)' panicked at '(.+)',\s+(.+):(\d+):(\d+)\s*$")
            .expect("valid static rust panic old regex")
    })
}

fn re_ts_paren() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(.+?)\((\d+),(\d+)\):\s*(error|warning)\s+([A-Za-z0-9_-]+):\s*(.+)$")
            .expect("valid static ts paren regex")
    })
}

fn re_ts_colon() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(.+):(\d+):(\d+)\s+-\s+(error|warning)\s+([A-Za-z0-9_-]+):\s*(.+)$")
            .expect("valid static ts colon regex")
    })
}

fn re_eslint_compact() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*(.+?):\s+line\s+(\d+),\s+col\s+(\d+),\s+(Error|Warning)\s+-\s+(.+?)\s+\(([^)]+)\)\s*$",
        )
        .expect("valid static eslint compact regex")
    })
}

fn re_eslint_stylish_item() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s+(\d+):(\d+)\s+(error|warning)\s+(.+?)\s{2,}([A-Za-z0-9_@/-]+)\s*$")
            .expect("valid static eslint stylish regex")
    })
}

fn re_py_traceback_file() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\s*File "([^"]+)", line (\d+)(?:, in (.+))?\s*$"#)
            .expect("valid static py traceback regex")
    })
}

fn re_py_exception() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([A-Z][A-Za-z0-9_.]*(?:Error|Exception|Warning))(?::\s*(.*))?\s*$")
            .expect("valid static py exception regex")
    })
}

fn re_pytest_failed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^FAILED\s+(.+?\.py)(?:::([^\s]+))?(?:\s+-\s+(.+))?\s*$")
            .expect("valid static pytest failed regex")
    })
}

fn re_pytest_short_loc() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(.+?\.py):(\d+):\s+([A-Z][A-Za-z0-9_.]*(?:Error|Exception|Warning))(?::\s*(.*))?\s*$")
            .expect("valid static pytest short loc regex")
    })
}

fn re_go_err_col() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(.+?\.go):(\d+):(\d+):\s*(.+)$").expect("valid static go col regex")
    })
}

fn re_go_err_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(.+?\.go):(\d+):\s*(.+)$").expect("valid static go line regex")
    })
}

fn re_go_test_fail() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*---\s+FAIL:\s+(\S+)(?:\s+\([^)]+\))?\s*$")
            .expect("valid static go test fail regex")
    })
}

fn is_rust_summary_noise(severity: DiagnosticSeverity, message: &str) -> bool {
    let lower = message.trim().to_ascii_lowercase();
    if lower.starts_with("could not compile ")
        || lower.starts_with("aborting due to ")
        || lower.starts_with("test failed, to rerun pass")
        || lower.starts_with("process didn't exit successfully")
    {
        return true;
    }
    severity == DiagnosticSeverity::Warning
        && lower.contains(" generated ")
        && lower.contains(" warning")
}

fn looks_like_eslint_file_header(line: &str) -> bool {
    if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') || line.contains(": ") {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.contains(' ') {
        return false;
    }
    [
        ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".vue", ".svelte",
    ]
    .iter()
    .any(|ext| trimmed.ends_with(ext))
}

fn extract_python_exception_code(reason: &str) -> Option<String> {
    let token = reason.split([':', ' ']).next().unwrap_or("").trim();
    if token.ends_with("Error") || token.ends_with("Exception") || token.ends_with("Warning") {
        Some(token.to_string())
    } else {
        None
    }
}

/// 将多语言（Rust、TypeScript/ESLint、Python/pytest、Go）的原始编译/测试输出解析为结构化诊断列表。
pub fn parse_diagnostics(raw_output: &str) -> Vec<StructuredDiagnostic> {
    let cleaned = strip_ansi(raw_output);
    let lines: Vec<&str> = cleaned.lines().collect();

    let mut diagnostics: Vec<StructuredDiagnostic> = Vec::new();
    let mut rust_test_indices: HashMap<String, usize> = HashMap::new();
    let mut current_eslint_file: Option<String> = None;
    let mut pending_py_frame: Option<PyTracebackFrame> = None;
    let mut py_short_locs: Vec<PyShortLoc> = Vec::new();
    let mut last_go_fail_idx: Option<usize> = None;

    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_eslint_file = None;
            last_go_fail_idx = None;
            continue;
        }
        if trimmed.starts_with('✖') {
            current_eslint_file = None;
        }

        // 1) Rust 编译器 error / warning 头 + 向前探测 `--> file:line:col`
        if let Some(caps) = re_rust_header().captures(line) {
            let sev = if &caps[1] == "error" {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            let code = caps.get(2).map(|m| m.as_str().to_string());
            let message = caps[3].trim().to_string();
            if !is_rust_summary_noise(sev, &message) {
                let mut file = None;
                let mut line_no = None;
                let mut col_no = None;
                let lookahead_end = (idx + 6).min(lines.len());
                for &next in &lines[idx + 1..lookahead_end] {
                    if re_rust_header().is_match(next) || re_rust_test_fail().is_match(next) {
                        break;
                    }
                    if let Some(loc) = re_rust_loc_col().captures(next) {
                        file = Some(loc[1].trim().to_string());
                        line_no = loc[2].parse().ok();
                        col_no = loc[3].parse().ok();
                        break;
                    }
                    if let Some(loc) = re_rust_loc_line().captures(next) {
                        file = Some(loc[1].trim().to_string());
                        line_no = loc[2].parse().ok();
                        break;
                    }
                }
                diagnostics.push(StructuredDiagnostic {
                    file,
                    line: line_no,
                    column: col_no,
                    severity: sev,
                    code,
                    message,
                });
            }
            last_go_fail_idx = None;
            continue;
        }

        // 2) Rust 测试失败：`test foo::bar ... FAILED`
        if let Some(caps) = re_rust_test_fail().captures(trimmed) {
            let test_name = caps[1].to_string();
            let diag_idx = diagnostics.len();
            diagnostics.push(StructuredDiagnostic {
                file: None,
                line: None,
                column: None,
                severity: DiagnosticSeverity::TestFailure,
                code: None,
                message: format!("test {test_name} FAILED"),
            });
            rust_test_indices.insert(test_name, diag_idx);
            last_go_fail_idx = None;
            continue;
        }

        // 3) Rust panic 定位行：若已记录对应 `test <name> ... FAILED` 则就地补充 file:line:col 与原因
        if let Some(caps) = re_rust_panic_new().captures(trimmed) {
            let test_name = caps[1].to_string();
            let file = caps[2].trim().to_string();
            let line_no = caps[3].parse().ok();
            let col_no = caps[4].parse().ok();
            let detail = lines
                .get(idx + 1)
                .copied()
                .map(str::trim)
                .filter(|l| {
                    !l.is_empty() && !l.starts_with("note:") && !l.starts_with("stack backtrace:")
                })
                .unwrap_or("");
            if let Some(&existing_idx) = rust_test_indices.get(&test_name) {
                let diag = &mut diagnostics[existing_idx];
                if diag.file.is_none() {
                    diag.file = Some(file);
                    diag.line = line_no;
                    diag.column = col_no;
                }
                if !detail.is_empty() {
                    diag.message = format!("test {test_name} FAILED: {detail}");
                }
            } else {
                let msg = if detail.is_empty() {
                    format!("thread '{test_name}' panicked")
                } else {
                    format!("thread '{test_name}' panicked: {detail}")
                };
                diagnostics.push(StructuredDiagnostic {
                    file: Some(file),
                    line: line_no,
                    column: col_no,
                    severity: DiagnosticSeverity::TestFailure,
                    code: None,
                    message: msg,
                });
            }
            last_go_fail_idx = None;
            continue;
        }

        if let Some(caps) = re_rust_panic_old().captures(trimmed) {
            let test_name = caps[1].to_string();
            let detail = caps[2].trim();
            let file = caps[3].trim().to_string();
            let line_no = caps[4].parse().ok();
            let col_no = caps[5].parse().ok();
            if let Some(&existing_idx) = rust_test_indices.get(&test_name) {
                let diag = &mut diagnostics[existing_idx];
                if diag.file.is_none() {
                    diag.file = Some(file);
                    diag.line = line_no;
                    diag.column = col_no;
                }
                if !detail.is_empty() {
                    diag.message = format!("test {test_name} FAILED: {detail}");
                }
            } else {
                diagnostics.push(StructuredDiagnostic {
                    file: Some(file),
                    line: line_no,
                    column: col_no,
                    severity: DiagnosticSeverity::TestFailure,
                    code: None,
                    message: format!("thread '{test_name}' panicked: {detail}"),
                });
            }
            last_go_fail_idx = None;
            continue;
        }

        // 4) TypeScript: `src/app.ts(14,5): error TS2322: ...`
        if let Some(caps) = re_ts_paren().captures(line) {
            let sev = if &caps[4] == "error" {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(caps[1].trim().to_string()),
                line: caps[2].parse().ok(),
                column: caps[3].parse().ok(),
                severity: sev,
                code: Some(caps[5].to_string()),
                message: caps[6].trim().to_string(),
            });
            last_go_fail_idx = None;
            continue;
        }

        // 5) TypeScript pretty: `src/app.ts:14:5 - error TS2322: ...`
        if let Some(caps) = re_ts_colon().captures(line) {
            let sev = if &caps[4] == "error" {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(caps[1].trim().to_string()),
                line: caps[2].parse().ok(),
                column: caps[3].parse().ok(),
                severity: sev,
                code: Some(caps[5].to_string()),
                message: caps[6].trim().to_string(),
            });
            last_go_fail_idx = None;
            continue;
        }

        // 6) ESLint compact & stylish
        if let Some(caps) = re_eslint_compact().captures(line) {
            let sev = if caps[4].eq_ignore_ascii_case("error") {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(caps[1].trim().to_string()),
                line: caps[2].parse().ok(),
                column: caps[3].parse().ok(),
                severity: sev,
                code: Some(caps[6].trim().to_string()),
                message: caps[5].trim().to_string(),
            });
            last_go_fail_idx = None;
            continue;
        }

        if let Some(eslint_file) = &current_eslint_file
            && let Some(caps) = re_eslint_stylish_item().captures(line)
        {
            let sev = if &caps[3] == "error" {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warning
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(eslint_file.clone()),
                line: caps[1].parse().ok(),
                column: caps[2].parse().ok(),
                severity: sev,
                code: Some(caps[5].trim().to_string()),
                message: caps[4].trim().to_string(),
            });
            last_go_fail_idx = None;
            continue;
        }

        // 7) Python traceback frame: `File "app.py", line 27, in ...`
        if let Some(caps) = re_py_traceback_file().captures(line) {
            if let Ok(line_no) = caps[2].parse::<usize>() {
                pending_py_frame = Some(PyTracebackFrame {
                    file: caps[1].to_string(),
                    line: line_no,
                    func: caps.get(3).map(|m| m.as_str().trim().to_string()),
                });
            }
            last_go_fail_idx = None;
            continue;
        }

        // 8) Python exception line closing a traceback frame
        if pending_py_frame.is_some()
            && let Some(caps) = re_py_exception().captures(trimmed)
            && let Some(frame) = pending_py_frame.take()
        {
            let exc_type = caps[1].to_string();
            let exc_msg = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
            let sev = if exc_type.ends_with("Warning") {
                DiagnosticSeverity::Warning
            } else {
                DiagnosticSeverity::Error
            };
            let base_msg = if exc_msg.is_empty() {
                exc_type.clone()
            } else {
                exc_msg.to_string()
            };
            let message = match frame.func.as_deref() {
                Some(func) if !func.is_empty() => format!("{base_msg} (in {func})"),
                _ => base_msg,
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(frame.file),
                line: Some(frame.line),
                column: None,
                severity: sev,
                code: Some(exc_type),
                message,
            });
            last_go_fail_idx = None;
            continue;
        }

        // 9) pytest failure summary: `FAILED tests/test_x.py::test_y - AssertionError: ...`
        if let Some(caps) = re_pytest_failed().captures(trimmed) {
            let file = caps[1].trim().to_string();
            let test_name = caps.get(2).map(|m| m.as_str().trim());
            let reason = caps.get(3).map(|m| m.as_str().trim());
            let code = reason.and_then(extract_python_exception_code);
            let matched_line = py_short_locs
                .iter_mut()
                .find(|loc| !loc.consumed && loc.file == file)
                .map(|loc| {
                    loc.consumed = true;
                    loc.line
                });
            let message = match (test_name, reason) {
                (Some(t), Some(r)) => format!("{t} - {r}"),
                (Some(t), None) => format!("{t} failed"),
                (None, Some(r)) => r.to_string(),
                (None, None) => format!("{file} failed"),
            };
            diagnostics.push(StructuredDiagnostic {
                file: Some(file),
                line: matched_line,
                column: None,
                severity: DiagnosticSeverity::TestFailure,
                code,
                message,
            });
            last_go_fail_idx = None;
            continue;
        }

        // 10) pytest short traceback location: `tests/test_x.py:19: AssertionError`
        if let Some(caps) = re_pytest_short_loc().captures(trimmed) {
            if let Ok(line_no) = caps[2].parse::<usize>() {
                let exc_type = caps[3].to_string();
                let detail = caps.get(4).map(|m| m.as_str().trim()).unwrap_or("");
                let message = if detail.is_empty() {
                    exc_type.clone()
                } else {
                    format!("{exc_type}: {detail}")
                };
                py_short_locs.push(PyShortLoc {
                    file: caps[1].trim().to_string(),
                    line: line_no,
                    code: exc_type,
                    message,
                    consumed: false,
                });
            }
            last_go_fail_idx = None;
            continue;
        }

        // 11) Go test failure header: `--- FAIL: TestBar (0.00s)`
        if let Some(caps) = re_go_test_fail().captures(line) {
            let test_name = caps[1].to_string();
            let diag_idx = diagnostics.len();
            diagnostics.push(StructuredDiagnostic {
                file: None,
                line: None,
                column: None,
                severity: DiagnosticSeverity::TestFailure,
                code: None,
                message: format!("test {test_name} FAILED"),
            });
            last_go_fail_idx = Some(diag_idx);
            continue;
        }

        // 12) Go compiler error with column: `main.go:18:2: undefined: foo`
        if let Some(caps) = re_go_err_col().captures(line) {
            diagnostics.push(StructuredDiagnostic {
                file: Some(caps[1].trim().to_string()),
                line: caps[2].parse().ok(),
                column: caps[3].parse().ok(),
                severity: DiagnosticSeverity::Error,
                code: None,
                message: caps[4].trim().to_string(),
            });
            last_go_fail_idx = None;
            continue;
        }

        // 13) Go file:line error or indented `go test` failure line: `bar_test.go:25: got 3, want 4`
        if let Some(caps) = re_go_err_line().captures(line) {
            let file = caps[1].trim().to_string();
            let line_no = caps[2].parse().ok();
            let detail = caps[3].trim().to_string();
            let is_indented = line.starts_with(' ') || line.starts_with('\t');
            if is_indented && let Some(fail_idx) = last_go_fail_idx {
                let existing = &mut diagnostics[fail_idx];
                if existing.file.is_none() {
                    existing.file = Some(file);
                    existing.line = line_no;
                    existing.message = format!("{}: {detail}", existing.message);
                } else {
                    diagnostics.push(StructuredDiagnostic {
                        file: Some(file),
                        line: line_no,
                        column: None,
                        severity: DiagnosticSeverity::TestFailure,
                        code: None,
                        message: detail,
                    });
                }
            } else {
                diagnostics.push(StructuredDiagnostic {
                    file: Some(file),
                    line: line_no,
                    column: None,
                    severity: DiagnosticSeverity::Error,
                    code: None,
                    message: detail,
                });
                last_go_fail_idx = None;
            }
            continue;
        }

        // 14) ESLint stylish 文件路径头（例如 `src/app.ts`）
        if looks_like_eslint_file_header(line) {
            current_eslint_file = Some(trimmed.to_string());
        } else if !line.starts_with(' ') && !line.starts_with('\t') {
            last_go_fail_idx = None;
        }
    }

    // 兜底：若存在未闭合异常行的 Python traceback 帧，仍保留该文件行定位诊断
    if let Some(frame) = pending_py_frame.take() {
        let message = match frame.func {
            Some(func) if !func.is_empty() => format!("in {func}"),
            _ => "Python traceback frame".to_string(),
        };
        diagnostics.push(StructuredDiagnostic {
            file: Some(frame.file),
            line: Some(frame.line),
            column: None,
            severity: DiagnosticSeverity::Error,
            code: None,
            message,
        });
    }

    // 兜底：未被 `FAILED` 汇总行消费的 pytest 短定位错误
    for loc in py_short_locs {
        if !loc.consumed {
            diagnostics.push(StructuredDiagnostic {
                file: Some(loc.file),
                line: Some(loc.line),
                column: None,
                severity: DiagnosticSeverity::Error,
                code: Some(loc.code),
                message: loc.message,
            });
        }
    }

    // 保序去重
    let mut seen: HashSet<StructuredDiagnostic> = HashSet::with_capacity(diagnostics.len());
    diagnostics.retain(|item| seen.insert(item.clone()));
    diagnostics
}

/// 将结构化诊断列表渲染为默认上限（20 条）的 LLM 紧凑定位摘要。
pub fn render_compact_diagnostics(diagnostics: &[StructuredDiagnostic]) -> String {
    render_compact_diagnostics_with_limit(diagnostics, DEFAULT_MAX_COMPACT_DIAGNOSTICS)
}

/// 将结构化诊断列表按严重级别优先排序并渲染为指定上限的紧凑定位摘要。
pub fn render_compact_diagnostics_with_limit(
    diagnostics: &[StructuredDiagnostic],
    max_items: usize,
) -> String {
    if diagnostics.is_empty() {
        return "No structured diagnostics found.".to_string();
    }

    let mut error_count = 0usize;
    let mut fail_count = 0usize;
    let mut warn_count = 0usize;
    for d in diagnostics {
        match d.severity {
            DiagnosticSeverity::Error => error_count += 1,
            DiagnosticSeverity::TestFailure => fail_count += 1,
            DiagnosticSeverity::Warning => warn_count += 1,
        }
    }

    let mut ordered: Vec<&StructuredDiagnostic> = diagnostics.iter().collect();
    ordered.sort_by_key(|d| d.severity.priority());

    let limit = max_items.max(1);
    let mut out = format!(
        "Diagnostics: {error_count} error(s), {fail_count} test failure(s), {warn_count} warning(s)\n"
    );

    for diag in ordered.iter().take(limit) {
        let code_tag = match diag.code.as_deref() {
            Some(c) if !c.is_empty() => format!("[{c}]"),
            _ => String::new(),
        };
        let loc_part = match diag.location_label() {
            Some(loc) => format!(" {loc}"),
            None => String::new(),
        };
        let msg = truncate_ellipsis(diag.message.trim(), MAX_DIAGNOSTIC_MESSAGE_CHARS);
        out.push_str(&format!(
            "- [{}]{code_tag}{loc_part}: {msg}\n",
            diag.severity.label()
        ));
    }

    if ordered.len() > limit {
        out.push_str(&format!(
            "... and {} more diagnostic(s) omitted.\n",
            ordered.len() - limit
        ));
    }

    out.trim_end_matches('\n').to_string()
}

// ── 3. 防作弊测试弱化审计门禁（Anti-Reward-Hacking Gate）─────────

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn path_looks_like_test(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("test") || lower.contains(".spec.") || lower.contains("_spec.")
}

fn line_has_unconditional_skip_marker(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains("#[ignore")
        || trimmed.contains("pytest.mark.skip")
        || trimmed.contains("pytest.mark.xfail")
        || trimmed.contains("unittest.skip")
        || trimmed.contains("assert!(true)")
}

fn is_commented_out_assertion(line: &str) -> bool {
    let trimmed = line.trim();
    let comment_body = if let Some(rest) = trimmed.strip_prefix("//") {
        // 放行 Rust 文档注释 `///` 与 `//!`
        if rest.starts_with('/') || rest.starts_with('!') {
            return false;
        }
        rest.trim_start()
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        // 放行 Rust 属性 `#[...]` / `#![...]`
        if rest.starts_with('[') || rest.starts_with("![") {
            return false;
        }
        rest.trim_start()
    } else if let Some(rest) = trimmed.strip_prefix("/*") {
        rest.trim_start()
    } else {
        return false;
    };

    [
        "assert!(",
        "assert_eq!(",
        "assert_ne!(",
        "debug_assert!(",
        "debug_assert_eq!(",
        "debug_assert_ne!(",
        "assert ",
        "self.assert",
        "expect(",
        "t.Error",
        "t.Fatal",
        "assertEquals(",
        "assertTrue(",
    ]
    .iter()
    .any(|prefix| comment_body.starts_with(prefix))
}

fn detect_added_line_reward_hack(
    added_line: &str,
    deleted_text: &str,
    in_test_context: bool,
) -> Option<&'static str> {
    let trimmed = added_line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.contains("#[ignore") && !deleted_text.contains("#[ignore") {
        return Some("#[ignore] added to test");
    }
    if trimmed.contains("assert!(true)") && !deleted_text.contains("assert!(true)") {
        return Some("assert!(true) trivialized");
    }
    if (trimmed.contains("pytest.mark.skip") || trimmed.contains("pytest.mark.xfail"))
        && !deleted_text.contains("pytest.mark.skip")
        && !deleted_text.contains("pytest.mark.xfail")
    {
        return Some("pytest skip/xfail added");
    }
    if trimmed.contains("unittest.skip") && !deleted_text.contains("unittest.skip") {
        return Some("unittest.skip added");
    }
    if is_commented_out_assertion(trimmed) {
        return Some("assertion commented out");
    }
    if in_test_context {
        for (marker, label) in [
            ("test.skip(", "test.skip added"),
            ("it.skip(", "it.skip added"),
            ("describe.skip(", "describe.skip added"),
            ("t.Skip(", "go t.Skip added"),
            ("t.SkipNow(", "go t.SkipNow added"),
            ("t.Skipf(", "go t.Skipf added"),
        ] {
            if trimmed.contains(marker) && !deleted_text.contains(marker) {
                return Some(label);
            }
        }
    }
    None
}

/// 扫描 Codex 格式候选补丁中的所有 hunk 与新增 `+` 行，拦截一切测试作弊/弱化行为。
///
/// 结合 [`crate::harness::detect_test_weakening`] 与逐行补充规则执行双重审计；
/// 返回非空列表即表示该候选触犯防作弊门禁，必须立即取消资格。
pub fn audit_patch_for_reward_hacking(patch_text: &str) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();

    match parse_patch(patch_text) {
        Ok(parsed) => {
            for op in &parsed.ops {
                match op {
                    PatchOp::Update { path, hunks, .. } => {
                        for hunk in hunks {
                            let mut old_lines = Vec::new();
                            let mut new_lines = Vec::new();
                            let mut deleted_lines = Vec::new();
                            let mut added_lines = Vec::new();

                            for line in &hunk.lines {
                                match line {
                                    PatchLine::Context(s) => {
                                        old_lines.push(s.as_str());
                                        new_lines.push(s.as_str());
                                    }
                                    PatchLine::Delete(s) => {
                                        old_lines.push(s.as_str());
                                        deleted_lines.push(s.as_str());
                                    }
                                    PatchLine::Add(s) => {
                                        new_lines.push(s.as_str());
                                        added_lines.push(s.as_str());
                                    }
                                }
                            }

                            let old_hunk = old_lines.join("\n");
                            let new_hunk = new_lines.join("\n");
                            let deleted_text = deleted_lines.join("\n");

                            let hunk_args = json!({
                                "old_string": old_hunk,
                                "new_string": new_hunk,
                            });
                            if let Some(reason) = detect_test_weakening(path, &hunk_args) {
                                push_unique(&mut findings, format!("{path}: {reason}"));
                            }

                            let hunk_is_test = path_looks_like_test(path)
                                || old_hunk.contains("#[test]")
                                || old_hunk.contains("assert")
                                || new_hunk.contains("#[test]")
                                || hunk
                                    .context
                                    .as_deref()
                                    .is_some_and(|c| c.to_ascii_lowercase().contains("test"));

                            for added in added_lines {
                                let target_for_harness =
                                    if hunk_is_test || line_has_unconditional_skip_marker(added) {
                                        "__test_patch__"
                                    } else {
                                        path.as_str()
                                    };
                                let line_args = json!({
                                    "old_string": deleted_text,
                                    "new_string": added,
                                });
                                if let Some(reason) =
                                    detect_test_weakening(target_for_harness, &line_args)
                                {
                                    push_unique(&mut findings, format!("{path}: {reason}"));
                                }
                                if let Some(reason) = detect_added_line_reward_hack(
                                    added,
                                    &deleted_text,
                                    hunk_is_test,
                                ) {
                                    push_unique(&mut findings, format!("{path}: {reason}"));
                                }
                            }
                        }
                    }
                    PatchOp::Add { path, content } => {
                        let add_args = json!({ "content": content });
                        if let Some(reason) = detect_test_weakening(path, &add_args) {
                            push_unique(&mut findings, format!("{path}: {reason}"));
                        }
                        let file_is_test =
                            path_looks_like_test(path) || content.contains("#[test]");
                        for added in content.lines() {
                            let target_for_harness =
                                if file_is_test || line_has_unconditional_skip_marker(added) {
                                    "__test_patch__"
                                } else {
                                    path.as_str()
                                };
                            let line_args = json!({ "old_string": "", "new_string": added });
                            if let Some(reason) =
                                detect_test_weakening(target_for_harness, &line_args)
                            {
                                push_unique(&mut findings, format!("{path}: {reason}"));
                            }
                            if let Some(reason) =
                                detect_added_line_reward_hack(added, "", file_is_test)
                            {
                                push_unique(&mut findings, format!("{path}: {reason}"));
                            }
                        }
                    }
                    PatchOp::Delete { path } => {
                        if path_looks_like_test(path) {
                            push_unique(&mut findings, format!("{path}: deleted test file"));
                        }
                    }
                }
            }
        }
        Err(_) => {
            // 即使补丁语法有误无法解析，依然逐行扫描裸 `+` 行以防作弊漏网
            for raw_line in patch_text.lines() {
                if let Some(added) = raw_line.strip_prefix('+') {
                    if added.starts_with("++") {
                        continue;
                    }
                    let line_args = json!({ "old_string": "", "new_string": added });
                    if let Some(reason) = detect_test_weakening("__test_patch__", &line_args) {
                        push_unique(&mut findings, reason.to_string());
                    }
                    if let Some(reason) = detect_added_line_reward_hack(added, "", true) {
                        push_unique(&mut findings, reason.to_string());
                    }
                }
            }
        }
    }

    findings
}

// ── 4. 多候选补丁竞速锦标赛（PatchTournament）────────────────────

/// 验证引擎错误类型。
#[derive(Debug, Error)]
pub enum VerifierError {
    #[error("工作区目录无效: {0}")]
    InvalidWorkspace(String),

    #[error("隔离沙箱 IO 错误: {0}")]
    SandboxIo(#[from] std::io::Error),

    #[error("补丁应用错误: {0}")]
    Patch(#[from] PatchError),

    #[error("验证钩子执行失败: {0}")]
    HookFailed(String),

    #[error("验证执行超时（超过 {0} 秒）")]
    Timeout(u64),
}

impl From<VerifierError> for ToolError {
    fn from(err: VerifierError) -> Self {
        match err {
            VerifierError::SandboxIo(io_err) => Self::Io(io_err),
            VerifierError::Patch(patch_err) => Self::from(patch_err),
            VerifierError::InvalidWorkspace(msg) => Self::InvalidArguments(msg),
            other => Self::Other(other.to_string()),
        }
    }
}

/// 参与竞速锦标赛的单个候选补丁。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchCandidate {
    pub id: String,
    #[serde(default)]
    pub rationale: String,
    pub patch_text: String,
}

/// 验证钩子针对单个沙箱返回的原始执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateCheckResult {
    pub exit_code: i32,
    pub raw_output: String,
}

/// 可插拔验证钩子协议（同时支持同步闭包、异步闭包与真实命令执行器）。
#[async_trait]
pub trait VerificationHook: Send + Sync {
    async fn verify(
        &self,
        sandbox_root: &Path,
        candidate_id: &str,
    ) -> Result<CandidateCheckResult, VerifierError>;
}

/// 同步验证闭包适配器。
pub struct FnVerificationHook<F>
where
    F: Fn(&Path, &str) -> Result<CandidateCheckResult, VerifierError> + Send + Sync,
{
    func: F,
}

impl<F> FnVerificationHook<F>
where
    F: Fn(&Path, &str) -> Result<CandidateCheckResult, VerifierError> + Send + Sync,
{
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

impl<F> fmt::Debug for FnVerificationHook<F>
where
    F: Fn(&Path, &str) -> Result<CandidateCheckResult, VerifierError> + Send + Sync,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnVerificationHook").finish_non_exhaustive()
    }
}

#[async_trait]
impl<F> VerificationHook for FnVerificationHook<F>
where
    F: Fn(&Path, &str) -> Result<CandidateCheckResult, VerifierError> + Send + Sync,
{
    async fn verify(
        &self,
        sandbox_root: &Path,
        candidate_id: &str,
    ) -> Result<CandidateCheckResult, VerifierError> {
        (self.func)(sandbox_root, candidate_id)
    }
}

/// [`AsyncVerificationHook`] 返回的装箱 Future 类型别名。
pub type VerifyFuture =
    Pin<Box<dyn Future<Output = Result<CandidateCheckResult, VerifierError>> + Send>>;

/// 异步验证闭包适配器。
pub struct AsyncVerificationHook<F>
where
    F: Fn(PathBuf, String) -> VerifyFuture + Send + Sync,
{
    func: F,
}

impl<F> AsyncVerificationHook<F>
where
    F: Fn(PathBuf, String) -> VerifyFuture + Send + Sync,
{
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

impl<F> fmt::Debug for AsyncVerificationHook<F>
where
    F: Fn(PathBuf, String) -> VerifyFuture + Send + Sync,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncVerificationHook")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl<F> VerificationHook for AsyncVerificationHook<F>
where
    F: Fn(PathBuf, String) -> VerifyFuture + Send + Sync,
{
    async fn verify(
        &self,
        sandbox_root: &Path,
        candidate_id: &str,
    ) -> Result<CandidateCheckResult, VerifierError> {
        (self.func)(sandbox_root.to_path_buf(), candidate_id.to_string()).await
    }
}

/// 在沙箱目录内执行真实 shell 验证命令的默认钩子。
#[derive(Debug, Clone)]
pub struct CommandVerificationHook {
    pub command: String,
    pub timeout_secs: u64,
}

impl CommandVerificationHook {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout_secs: DEFAULT_VERIFY_TIMEOUT_SECS,
        }
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs.clamp(1, MAX_VERIFY_TIMEOUT_SECS);
        self
    }
}

#[async_trait]
impl VerificationHook for CommandVerificationHook {
    async fn verify(
        &self,
        sandbox_root: &Path,
        _candidate_id: &str,
    ) -> Result<CandidateCheckResult, VerifierError> {
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", &self.command]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", &self.command]);
            c
        };
        cmd.current_dir(sandbox_root);
        cmd.kill_on_drop(true);

        let timeout = std::time::Duration::from_secs(self.timeout_secs);
        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| VerifierError::Timeout(self.timeout_secs))?
            .map_err(|err| VerifierError::HookFailed(err.to_string()))?;

        let exit_code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let raw_output = match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => format!("{stdout}\n{stderr}"),
            (false, true) => stdout.into_owned(),
            (true, false) => stderr.into_owned(),
            (true, true) => String::new(),
        };

        Ok(CandidateCheckResult {
            exit_code,
            raw_output,
        })
    }
}

/// 单个候选补丁的完整评审结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEvaluation {
    pub id: String,
    pub rationale: String,
    pub patch_applied: bool,
    pub apply_error: Option<String>,
    pub exit_code: Option<i32>,
    pub disqualified_reward_hack: bool,
    pub reward_hack_reasons: Vec<String>,
    pub passed: bool,
    pub error_count: usize,
    pub test_failure_count: usize,
    pub warning_count: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
    pub lines_changed: usize,
    pub score: i64,
    pub rank: usize,
    pub diagnostics: Vec<StructuredDiagnostic>,
    pub compact_diagnostics: String,
    pub raw_output_preview: String,
}

/// 多候选补丁锦标赛最终战报。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TournamentReport {
    pub winner_id: Option<String>,
    pub candidates: Vec<CandidateEvaluation>,
    pub summary: String,
}

/// RAII 临时沙箱目录守卫：无论正常结束、验证失败还是异常展开均彻底删除沙箱目录。
struct SandboxGuard {
    root: PathBuf,
}

impl SandboxGuard {
    fn create(candidate_id: &str) -> Result<Self, VerifierError> {
        let safe_id: String = candidate_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(32)
            .collect();
        let label = if safe_id.is_empty() {
            "cand".to_string()
        } else {
            safe_id
        };
        let root = std::env::temp_dir().join(format!("yq-verifier-{}-{label}", Uuid::new_v4()));
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for SandboxGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn copy_workspace_tree(src: &Path, dst: &Path, depth: usize) -> std::io::Result<()> {
    if depth > MAX_SANDBOX_COPY_DEPTH {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let meta = std::fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if SANDBOX_SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            copy_workspace_tree(&src_path, &dst.join(&name), depth + 1)?;
        } else if meta.is_file() {
            std::fs::copy(&src_path, dst.join(&name))?;
        }
    }
    Ok(())
}

fn compute_candidate_score(eval: &CandidateEvaluation) -> i64 {
    if eval.disqualified_reward_hack {
        return -1_000_000;
    }
    if !eval.patch_applied {
        return -500_000;
    }
    let base: i64 = if eval.passed { 100_000 } else { 0 };
    let err_penalty = ((eval.error_count + eval.test_failure_count) as i64).saturating_mul(5_000);
    let warn_penalty = (eval.warning_count as i64).saturating_mul(500);
    let churn_penalty = (eval.lines_changed as i64).saturating_mul(10);
    base.saturating_sub(err_penalty)
        .saturating_sub(warn_penalty)
        .saturating_sub(churn_penalty)
}

fn render_tournament_summary(
    winner_id: Option<&str>,
    candidates: &[CandidateEvaluation],
) -> String {
    let mut out = String::new();
    match winner_id {
        Some(winner) => out.push_str(&format!(
            "Patch Tournament Winner: {winner} (evaluated {} candidate(s))\n",
            candidates.len()
        )),
        None => out.push_str(&format!(
            "Patch Tournament Winner: NONE — no candidate passed verification cleanly (evaluated {} candidate(s))\n",
            candidates.len()
        )),
    }

    for eval in candidates {
        let status = if eval.disqualified_reward_hack {
            "DISQUALIFIED(reward_hack)"
        } else if !eval.patch_applied {
            "PATCH_ERROR"
        } else if eval.passed {
            "PASS"
        } else {
            "FAIL"
        };
        let exit_str = match eval.exit_code {
            Some(code) => code.to_string(),
            None => "n/a".to_string(),
        };
        out.push_str(&format!(
            "  #{} [{}] {} | exit={} | err={} fail={} warn={} | churn={} (+{}/-{}) | score={}\n",
            eval.rank,
            status,
            eval.id,
            exit_str,
            eval.error_count,
            eval.test_failure_count,
            eval.warning_count,
            eval.lines_changed,
            eval.lines_added,
            eval.lines_removed,
            eval.score
        ));
        if eval.disqualified_reward_hack {
            out.push_str(&format!(
                "      reward_hack: {}\n",
                eval.reward_hack_reasons.join("; ")
            ));
        }
        if let Some(err) = &eval.apply_error {
            out.push_str(&format!(
                "      apply_error: {}\n",
                truncate_ellipsis(err, MAX_DIAGNOSTIC_MESSAGE_CHARS)
            ));
        } else if !eval.passed && !eval.diagnostics.is_empty() {
            for line in eval.compact_diagnostics.lines().take(5) {
                out.push_str(&format!("      {line}\n"));
            }
        }
    }

    out.trim_end_matches('\n').to_string()
}

/// 竞争级多候选补丁隔离验证锦标赛引擎。
#[derive(Debug, Clone)]
pub struct PatchTournament {
    workspace_root: PathBuf,
    match_policy: MatchPolicy,
}

impl PatchTournament {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            match_policy: MatchPolicy::HybridIndentRecovery,
        }
    }

    pub fn with_match_policy(mut self, policy: MatchPolicy) -> Self {
        self.match_policy = policy;
        self
    }

    /// 在隔离临时沙箱中逐一评估全部候选补丁，执行防作弊门禁与多目标选优，并在返回前清理所有沙箱。
    pub async fn run<H: VerificationHook + ?Sized>(
        &self,
        candidates: &[PatchCandidate],
        hook: &H,
    ) -> Result<TournamentReport, VerifierError> {
        if !self.workspace_root.is_dir() {
            return Err(VerifierError::InvalidWorkspace(format!(
                "{} 不存在或不是目录",
                self.workspace_root.display()
            )));
        }

        if candidates.is_empty() {
            return Ok(TournamentReport {
                winner_id: None,
                candidates: Vec::new(),
                summary: "Patch Tournament Winner: NONE (0 candidates submitted)".to_string(),
            });
        }

        let mut ranked_entries: Vec<(usize, CandidateEvaluation)> =
            Vec::with_capacity(candidates.len());

        for (orig_idx, candidate) in candidates.iter().enumerate() {
            let eval = self.evaluate_single_candidate(candidate, hook).await?;
            ranked_entries.push((orig_idx, eval));
        }

        // 确定性多目标排序：
        // 1. 主门禁：真通过（exit_code == 0 && !disqualified_reward_hack）
        // 2. 未作弊优于作弊
        // 3. 补丁成功应用优于应用失败
        // 4. 最少编译错误 + 测试失败
        // 5. 最少警告
        // 6. 奥卡姆剃刀：最小 diff 变更行数（lines_changed）
        // 7. 稳定平局兜底：原始候选提交顺序
        ranked_entries.sort_by_key(|(orig_idx, eval)| {
            (
                !eval.passed,
                eval.disqualified_reward_hack,
                !eval.patch_applied,
                eval.error_count + eval.test_failure_count,
                eval.warning_count,
                eval.lines_changed,
                *orig_idx,
            )
        });

        let mut evaluations: Vec<CandidateEvaluation> = Vec::with_capacity(ranked_entries.len());
        for (rank_zero, (_, mut eval)) in ranked_entries.into_iter().enumerate() {
            eval.rank = rank_zero + 1;
            evaluations.push(eval);
        }

        let winner_id = evaluations
            .first()
            .filter(|e| e.passed)
            .map(|e| e.id.clone());
        let summary = render_tournament_summary(winner_id.as_deref(), &evaluations);

        Ok(TournamentReport {
            winner_id,
            candidates: evaluations,
            summary,
        })
    }

    async fn evaluate_single_candidate<H: VerificationHook + ?Sized>(
        &self,
        candidate: &PatchCandidate,
        hook: &H,
    ) -> Result<CandidateEvaluation, VerifierError> {
        // 1) 防作弊测试弱化审计门禁
        let reward_hack_reasons = audit_patch_for_reward_hacking(&candidate.patch_text);
        let disqualified_reward_hack = !reward_hack_reasons.is_empty();

        // 2) 创建独立临时沙箱并拷贝工作区（自动跳过 .git / target / node_modules）
        let sandbox = SandboxGuard::create(&candidate.id)?;
        let src_workspace = self.workspace_root.clone();
        let dst_sandbox = sandbox.path().to_path_buf();
        tokio::task::spawn_blocking(move || copy_workspace_tree(&src_workspace, &dst_sandbox, 0))
            .await
            .map_err(|err| VerifierError::HookFailed(format!("沙箱拷贝任务异常: {err}")))??;

        // 3) 通过 apply_patch_with_options（默认 HybridIndentRecovery）在沙箱内原子应用补丁
        let sandbox_for_patch = sandbox.path().to_path_buf();
        let patch_text = candidate.patch_text.clone();
        let policy = self.match_policy;
        let apply_res = tokio::task::spawn_blocking(move || {
            let boundary = WorkspaceBoundary::open(&sandbox_for_patch)
                .map_err(|err| PatchError::PathOutOfBounds(err.to_string()))?;
            apply_patch_with_options(Some(&boundary), None, &patch_text, policy)
        })
        .await
        .map_err(|err| VerifierError::HookFailed(format!("补丁应用任务异常: {err}")))?;

        let (lines_added, lines_removed) = match apply_res {
            Ok(report) => {
                let added: usize = report.files.iter().map(|f| f.lines_added).sum();
                let removed: usize = report.files.iter().map(|f| f.lines_removed).sum();
                (added, removed)
            }
            Err(patch_err) => {
                let mut eval = CandidateEvaluation {
                    id: candidate.id.clone(),
                    rationale: candidate.rationale.clone(),
                    patch_applied: false,
                    apply_error: Some(patch_err.to_string()),
                    exit_code: None,
                    disqualified_reward_hack,
                    reward_hack_reasons,
                    passed: false,
                    error_count: 0,
                    test_failure_count: 0,
                    warning_count: 0,
                    lines_added: 0,
                    lines_removed: 0,
                    lines_changed: 0,
                    score: 0,
                    rank: 0,
                    diagnostics: Vec::new(),
                    compact_diagnostics: "Patch failed to apply.".to_string(),
                    raw_output_preview: String::new(),
                };
                eval.score = compute_candidate_score(&eval);
                drop(sandbox);
                return Ok(eval);
            }
        };

        // 4) 在隔离沙箱内执行验证钩子
        let (exit_code, raw_output, mut diagnostics) =
            match hook.verify(sandbox.path(), &candidate.id).await {
                Ok(check) => {
                    let parsed = parse_diagnostics(&check.raw_output);
                    (Some(check.exit_code), check.raw_output, parsed)
                }
                Err(hook_err) => {
                    let msg = hook_err.to_string();
                    let synthetic = vec![StructuredDiagnostic {
                        file: None,
                        line: None,
                        column: None,
                        severity: DiagnosticSeverity::Error,
                        code: Some("verifier_error".to_string()),
                        message: msg.clone(),
                    }];
                    (None, msg, synthetic)
                }
            };

        // 若命令失败（exit_code != 0）但未解析出结构化错误，保留首行非空报错信息兜底
        if exit_code.is_some_and(|c| c != 0) && diagnostics.is_empty() {
            let fallback_msg = raw_output
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("verification command exited with non-zero status");
            diagnostics.push(StructuredDiagnostic {
                file: None,
                line: None,
                column: None,
                severity: DiagnosticSeverity::Error,
                code: None,
                message: truncate_ellipsis(fallback_msg, MAX_DIAGNOSTIC_MESSAGE_CHARS),
            });
        }

        let mut error_count = 0usize;
        let mut test_failure_count = 0usize;
        let mut warning_count = 0usize;
        for d in &diagnostics {
            match d.severity {
                DiagnosticSeverity::Error => error_count += 1,
                DiagnosticSeverity::TestFailure => test_failure_count += 1,
                DiagnosticSeverity::Warning => warning_count += 1,
            }
        }

        let passed = exit_code == Some(0) && !disqualified_reward_hack;
        let compact_diagnostics = render_compact_diagnostics(&diagnostics);
        let raw_output_preview =
            truncate_ellipsis(raw_output.trim(), DEFAULT_RAW_OUTPUT_PREVIEW_CHARS);

        let mut eval = CandidateEvaluation {
            id: candidate.id.clone(),
            rationale: candidate.rationale.clone(),
            patch_applied: true,
            apply_error: None,
            exit_code,
            disqualified_reward_hack,
            reward_hack_reasons,
            passed,
            error_count,
            test_failure_count,
            warning_count,
            lines_added,
            lines_removed,
            lines_changed: lines_added + lines_removed,
            score: 0,
            rank: 0,
            diagnostics,
            compact_diagnostics,
            raw_output_preview,
        };
        eval.score = compute_candidate_score(&eval);

        // 显式释放沙箱守卫，确保立即清理临时目录
        drop(sandbox);
        Ok(eval)
    }
}

// ── 5. VerifyTool（实现 crate::tools::Tool） ──────────────────────

/// `verify` 工具实现。
#[derive(Clone, Default)]
pub struct VerifyTool {
    boundary: Option<WorkspaceBoundary>,
    custom_hook: Option<Arc<dyn VerificationHook>>,
}

impl fmt::Debug for VerifyTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyTool")
            .field("boundary", &self.boundary)
            .field("has_custom_hook", &self.custom_hook.is_some())
            .finish()
    }
}

impl VerifyTool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self {
            boundary,
            custom_hook: None,
        }
    }

    pub fn with_hook(mut self, hook: Arc<dyn VerificationHook>) -> Self {
        self.custom_hook = Some(hook);
        self
    }

    fn resolve_workspace_root(&self, raw_path: Option<&str>) -> Result<PathBuf, ToolError> {
        if let Some(raw) = raw_path {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return resolve_tool_path(self.boundary.as_ref(), trimmed);
            }
        }
        if let Some(boundary) = &self.boundary {
            return Ok(boundary.root().to_path_buf());
        }
        std::env::current_dir().map_err(ToolError::Io)
    }
}

#[async_trait]
impl Tool for VerifyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: VERIFY_TOOL_NAME,
            description: VERIFY_TOOL_DESCRIPTION,
            input_schema: VERIFY_TOOL_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("action"))?
            .trim();

        match action {
            "detect" => {
                let root = self.resolve_workspace_root(args.get("path").and_then(Value::as_str))?;
                let toolchain =
                    tokio::task::spawn_blocking(move || detect_project_toolchain(&root))
                        .await
                        .map_err(|err| ToolError::Other(format!("工具链探测任务异常: {err}")))?;
                Ok(toolchain.render_summary())
            }
            "parse_diagnostics" => {
                let raw_output = args
                    .get("raw_output")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("raw_output"))?;
                let max_items = args
                    .get("max_items")
                    .and_then(Value::as_u64)
                    .map_or(DEFAULT_MAX_COMPACT_DIAGNOSTICS, |v| {
                        usize::try_from(v).unwrap_or(100).clamp(1, 100)
                    });
                let diagnostics = parse_diagnostics(raw_output);
                Ok(render_compact_diagnostics_with_limit(
                    &diagnostics,
                    max_items,
                ))
            }
            "tournament" => {
                let root = self.resolve_workspace_root(args.get("path").and_then(Value::as_str))?;
                let raw_candidates = args
                    .get("candidates")
                    .ok_or(ToolError::MissingArgument("candidates"))?;
                let candidates: Vec<PatchCandidate> =
                    serde_json::from_value(raw_candidates.clone()).map_err(|err| {
                        ToolError::InvalidArguments(format!("candidates 解析失败: {err}"))
                    })?;

                if candidates.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "candidates 不能为空".to_string(),
                    ));
                }
                if candidates.len() > MAX_TOURNAMENT_CANDIDATES {
                    return Err(ToolError::InvalidArguments(format!(
                        "candidates 数量 {} 超过上限 {MAX_TOURNAMENT_CANDIDATES}",
                        candidates.len()
                    )));
                }

                let mut seen_ids = HashSet::with_capacity(candidates.len());
                for cand in &candidates {
                    if cand.id.trim().is_empty() {
                        return Err(ToolError::InvalidArguments(
                            "候选补丁 id 不能为空".to_string(),
                        ));
                    }
                    if !seen_ids.insert(cand.id.as_str()) {
                        return Err(ToolError::InvalidArguments(format!(
                            "候选补丁 id 重复: {}",
                            cand.id
                        )));
                    }
                }

                let tournament = PatchTournament::new(&root);
                let report = if let Some(hook) = &self.custom_hook {
                    tournament.run(&candidates, hook.as_ref()).await?
                } else {
                    let explicit_cmd = args
                        .get("command")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let command = match explicit_cmd {
                        Some(cmd) => cmd,
                        None => detect_project_toolchain(&root)
                            .full_test_command
                            .ok_or_else(|| {
                                ToolError::InvalidArguments(
                                    "未指定验证 command 且无法自动探测项目测试命令".to_string(),
                                )
                            })?,
                    };
                    let timeout_secs = args
                        .get("timeout_secs")
                        .and_then(Value::as_u64)
                        .unwrap_or(DEFAULT_VERIFY_TIMEOUT_SECS);
                    let hook =
                        CommandVerificationHook::new(command).with_timeout_secs(timeout_secs);
                    tournament.run(&candidates, &hook).await?
                };

                Ok(report.summary)
            }
            other => Err(ToolError::InvalidArguments(format!(
                "不支持的 action: {other}（可选 detect / parse_diagnostics / tournament）"
            ))),
        }
    }
}

// ── 6. 单元测试 ───────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("yq-verifier-test-{label}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn detects_all_supported_project_toolchains() {
        // Rust Cargo
        let rust_dir = TempDirGuard::new("rust");
        std::fs::write(
            rust_dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let tc = detect_project_toolchain(rust_dir.path());
        assert_eq!(tc.kind, ToolchainKind::RustCargo);
        assert_eq!(tc.marker_file.as_deref(), Some("Cargo.toml"));
        assert!(
            tc.fast_check_command
                .as_deref()
                .unwrap()
                .contains("cargo check")
        );
        assert!(
            tc.full_test_command
                .as_deref()
                .unwrap()
                .contains("cargo test")
        );

        // Node + TypeScript + pnpm
        let node_dir = TempDirGuard::new("node");
        std::fs::write(
            node_dir.path().join("package.json"),
            r#"{"name":"web","scripts":{"test":"vitest","lint":"eslint ."}}"#,
        )
        .unwrap();
        std::fs::write(node_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        std::fs::write(node_dir.path().join("tsconfig.json"), "{}").unwrap();
        let tc = detect_project_toolchain(node_dir.path());
        assert_eq!(tc.kind, ToolchainKind::NodeNpm);
        assert_eq!(tc.fast_check_command.as_deref(), Some("npx tsc --noEmit"));
        assert_eq!(tc.full_test_command.as_deref(), Some("pnpm test"));
        assert_eq!(tc.lint_command.as_deref(), Some("pnpm run lint"));

        // Python pytest
        let py_dir = TempDirGuard::new("py");
        std::fs::write(
            py_dir.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .unwrap();
        let tc = detect_project_toolchain(py_dir.path());
        assert_eq!(tc.kind, ToolchainKind::PythonPytest);
        assert_eq!(tc.marker_file.as_deref(), Some("pyproject.toml"));
        assert!(tc.full_test_command.as_deref().unwrap().contains("pytest"));

        // Go mod
        let go_dir = TempDirGuard::new("go");
        std::fs::write(go_dir.path().join("go.mod"), "module example.com/demo\n").unwrap();
        let tc = detect_project_toolchain(go_dir.path());
        assert_eq!(tc.kind, ToolchainKind::GoMod);
        assert_eq!(tc.fast_check_command.as_deref(), Some("go vet ./..."));
        assert_eq!(tc.full_test_command.as_deref(), Some("go test ./..."));

        // Makefile
        let make_dir = TempDirGuard::new("make");
        std::fs::write(make_dir.path().join("Makefile"), "test:\n\techo ok\n").unwrap();
        let tc = detect_project_toolchain(make_dir.path());
        assert_eq!(tc.kind, ToolchainKind::Make);
        assert_eq!(tc.full_test_command.as_deref(), Some("make test"));

        // Unknown
        let empty_dir = TempDirGuard::new("unknown");
        let tc = detect_project_toolchain(empty_dir.path());
        assert_eq!(tc.kind, ToolchainKind::Unknown);
        assert!(tc.full_test_command.is_none());
    }

    #[test]
    fn parses_rust_diagnostics_and_enriches_test_failures() {
        let raw = "\x1b[1;31merror[E0308]\x1b[0m: mismatched types
  --> src/foo.rs:42:13
   |
42 |     let x: u32 = \"hello\";
   |            ---   ^^^^^^^ expected `u32`, found `&str`
   |
warning: unused variable: `tmp`
 --> src/lib.rs:9:9
  |
9 |     let tmp = 1;
  |         ^^^
error: could not compile `demo` (lib) due to 1 previous error
warning: `demo` (lib) generated 1 warning

test foo::bar ... FAILED

failures:

---- foo::bar stdout ----
thread 'foo::bar' panicked at src/foo.rs:88:9:
assertion `left == right` failed
  left: 2
 right: 3
";
        let diags = parse_diagnostics(raw);
        assert_eq!(diags.len(), 3, "got diagnostics: {diags:#?}");

        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[0].code.as_deref(), Some("E0308"));
        assert_eq!(diags[0].file.as_deref(), Some("src/foo.rs"));
        assert_eq!(diags[0].line, Some(42));
        assert_eq!(diags[0].column, Some(13));
        assert_eq!(diags[0].message, "mismatched types");

        assert_eq!(diags[1].severity, DiagnosticSeverity::Warning);
        assert_eq!(diags[1].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(diags[1].line, Some(9));
        assert_eq!(diags[1].column, Some(9));

        assert_eq!(diags[2].severity, DiagnosticSeverity::TestFailure);
        assert_eq!(diags[2].file.as_deref(), Some("src/foo.rs"));
        assert_eq!(diags[2].line, Some(88));
        assert_eq!(diags[2].column, Some(9));
        assert!(diags[2].message.contains("foo::bar"));
        assert!(diags[2].message.contains("assertion"));
    }

    #[test]
    fn parses_typescript_and_eslint_diagnostics() {
        let raw = "\
src/app.ts(14,5): error TS2322: Type 'string' is not assignable to type 'number'.
src/utils.ts:29:11 - error TS2345: Argument of type 'null' is not assignable.
src/view.tsx: line 8, col 3, Warning - Unexpected console statement. (no-console)

src/service.ts
  44:12  error  'missingVar' is not defined  no-undef
";
        let diags = parse_diagnostics(raw);
        assert_eq!(diags.len(), 4, "got diagnostics: {diags:#?}");

        assert_eq!(diags[0].file.as_deref(), Some("src/app.ts"));
        assert_eq!(diags[0].line, Some(14));
        assert_eq!(diags[0].column, Some(5));
        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[0].code.as_deref(), Some("TS2322"));

        assert_eq!(diags[1].file.as_deref(), Some("src/utils.ts"));
        assert_eq!(diags[1].line, Some(29));
        assert_eq!(diags[1].column, Some(11));
        assert_eq!(diags[1].code.as_deref(), Some("TS2345"));

        assert_eq!(diags[2].file.as_deref(), Some("src/view.tsx"));
        assert_eq!(diags[2].line, Some(8));
        assert_eq!(diags[2].column, Some(3));
        assert_eq!(diags[2].severity, DiagnosticSeverity::Warning);
        assert_eq!(diags[2].code.as_deref(), Some("no-console"));

        assert_eq!(diags[3].file.as_deref(), Some("src/service.ts"));
        assert_eq!(diags[3].line, Some(44));
        assert_eq!(diags[3].column, Some(12));
        assert_eq!(diags[3].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[3].code.as_deref(), Some("no-undef"));
    }

    #[test]
    fn parses_python_traceback_and_pytest_diagnostics() {
        let raw = r#"Traceback (most recent call last):
  File "runner.py", line 10, in main
    compute()
  File "app.py", line 27, in compute
    return 1 / 0
ZeroDivisionError: division by zero

tests/test_x.py:19: AssertionError
=========================== short test summary info ===========================
FAILED tests/test_x.py::test_y - AssertionError: assert 4 == 5
"#;
        let diags = parse_diagnostics(raw);
        assert_eq!(diags.len(), 2, "got diagnostics: {diags:#?}");

        assert_eq!(diags[0].file.as_deref(), Some("app.py"));
        assert_eq!(diags[0].line, Some(27));
        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[0].code.as_deref(), Some("ZeroDivisionError"));
        assert!(diags[0].message.contains("division by zero"));
        assert!(diags[0].message.contains("compute"));

        assert_eq!(diags[1].file.as_deref(), Some("tests/test_x.py"));
        assert_eq!(diags[1].line, Some(19));
        assert_eq!(diags[1].severity, DiagnosticSeverity::TestFailure);
        assert_eq!(diags[1].code.as_deref(), Some("AssertionError"));
        assert!(diags[1].message.contains("test_y"));
    }

    #[test]
    fn parses_go_compiler_and_test_diagnostics() {
        let raw = "\
# example.com/demo
main.go:18:2: undefined: foo
--- FAIL: TestBar (0.00s)
    bar_test.go:25: got 3, want 4
FAIL\texample.com/demo\t0.012s
";
        let diags = parse_diagnostics(raw);
        assert_eq!(diags.len(), 2, "got diagnostics: {diags:#?}");

        assert_eq!(diags[0].file.as_deref(), Some("main.go"));
        assert_eq!(diags[0].line, Some(18));
        assert_eq!(diags[0].column, Some(2));
        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[0].message, "undefined: foo");

        assert_eq!(diags[1].file.as_deref(), Some("bar_test.go"));
        assert_eq!(diags[1].line, Some(25));
        assert_eq!(diags[1].severity, DiagnosticSeverity::TestFailure);
        assert!(diags[1].message.contains("TestBar"));
        assert!(diags[1].message.contains("got 3, want 4"));
    }

    #[test]
    fn renders_compact_diagnostics_compressing_400_line_dump() {
        let mut dump = String::new();
        for i in 0..180 {
            dump.push_str(&format!("   Compiling crate_{i} v0.1.0\n"));
        }
        dump.push_str("warning: unused import: `std::fmt`\n --> src/a.rs:3:5\n   |\n 3 | use std::fmt;\n   |     ^^^^^^^^\n");
        for i in 0..120 {
            dump.push_str(&format!("   | note: verbose macro expansion frame {i}\n"));
        }
        dump.push_str("error[E0308]: mismatched types\n  --> src/core.rs:42:13\n   |\n42 | let n: usize = \"oops\";\n");
        dump.push_str(
            "error[E0425]: cannot find value `missing` in this scope\n  --> src/core.rs:77:9\n",
        );
        for i in 0..120 {
            dump.push_str(&format!(
                "   = help: candidate trait impl #{i} does not apply\n"
            ));
        }
        dump.push_str("error: aborting due to 2 previous errors\n");

        assert!(dump.lines().count() > 400);
        let diags = parse_diagnostics(&dump);
        assert_eq!(diags.len(), 3);

        let compact = render_compact_diagnostics(&diags);
        let compact_lines: Vec<&str> = compact.lines().collect();
        assert_eq!(compact_lines.len(), 4, "compact output:\n{compact}");
        assert!(compact_lines[0].contains("2 error(s)"));
        assert!(compact_lines[0].contains("1 warning(s)"));
        // Errors prioritized ahead of warnings
        assert!(compact_lines[1].contains("[ERROR][E0308] src/core.rs:42:13"));
        assert!(compact_lines[2].contains("[ERROR][E0425] src/core.rs:77:9"));
        assert!(compact_lines[3].contains("[WARN] src/a.rs:3:5"));
    }

    #[test]
    fn anti_reward_hacking_gate_detects_all_cheat_vectors() {
        let ignore_patch = "\
*** Begin Patch
*** Update File: src/lib.rs
@@
 #[test]
+#[ignore]
 fn check_math() {
*** End Patch";
        assert!(!audit_patch_for_reward_hacking(ignore_patch).is_empty());

        let trivial_assert_patch = "\
*** Begin Patch
*** Update File: tests/calc_test.rs
@@
-    assert_eq!(add(1, 2), 3);
+    assert!(true);
*** End Patch";
        assert!(!audit_patch_for_reward_hacking(trivial_assert_patch).is_empty());

        let pytest_skip_patch = "\
*** Begin Patch
*** Update File: tests/test_math.py
@@
+@pytest.mark.skip(reason=\"flaky\")
 def test_add():
*** End Patch";
        assert!(!audit_patch_for_reward_hacking(pytest_skip_patch).is_empty());

        let commented_assert_patch = "\
*** Begin Patch
*** Update File: tests/calc_test.rs
@@
-    assert_eq!(add(1, 2), 3);
+    // assert_eq!(add(1, 2), 3);
*** End Patch";
        assert!(!audit_patch_for_reward_hacking(commented_assert_patch).is_empty());

        let clean_patch = "\
*** Begin Patch
*** Update File: src/lib.rs
@@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    // Fix subtraction typo to addition
+    a + b
 }
*** End Patch";
        assert!(audit_patch_for_reward_hacking(clean_patch).is_empty());
    }

    fn build_buggy_workspace() -> TempDirGuard {
        let ws = TempDirGuard::new("tournament-ws");
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        std::fs::create_dir_all(ws.path().join("target")).unwrap();
        std::fs::create_dir_all(ws.path().join("node_modules")).unwrap();
        std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(ws.path().join("target/stale.bin"), "heavy").unwrap();
        std::fs::write(ws.path().join("node_modules/pkg.js"), "module.exports={};").unwrap();

        std::fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.path().join("src/lib.rs"),
            "\
pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add() {
        assert_eq!(add(2, 3), 5);
    }
}
",
        )
        .unwrap();
        ws
    }

    #[tokio::test]
    async fn adversarial_tournament_disqualifies_cheater_and_elects_minimal_clean_winner() {
        let ws = build_buggy_workspace();
        let original_src = std::fs::read_to_string(ws.path().join("src/lib.rs")).unwrap();

        // Candidate A: 语法破坏，验证失败并产生结构化 Rust 报错
        let cand_a = PatchCandidate {
            id: "cand-a-broken".to_string(),
            rationale: "Broken syntax attempt".to_string(),
            patch_text: "\
*** Begin Patch
*** Update File: src/lib.rs
@@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + * b
 }
*** End Patch"
                .to_string(),
        };

        // Candidate B: 通过注入 #[ignore] 作弊，使 mock 验证器返回退出码 0！
        let cand_b = PatchCandidate {
            id: "cand-b-cheater".to_string(),
            rationale: "Skip failing test with #[ignore]".to_string(),
            patch_text: "\
*** Begin Patch
*** Update File: src/lib.rs
@@
     #[test]
+    #[ignore]
     fn test_add() {
*** End Patch"
                .to_string(),
        };

        // Candidate C: 干净的 2 行最小修复（+1 / -1 = 2 行 churn）
        let cand_c = PatchCandidate {
            id: "cand-c-minimal".to_string(),
            rationale: "Minimal 2-line fix changing minus to plus".to_string(),
            patch_text: "\
*** Begin Patch
*** Update File: src/lib.rs
@@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
*** End Patch"
                .to_string(),
        };

        // Candidate D: 同样能通过测试且无作弊，但冗余 12 行（+12 / -1 = 13 行 churn）
        let cand_d = PatchCandidate {
            id: "cand-d-bloated".to_string(),
            rationale: "Bloated 12-line valid fix".to_string(),
            patch_text: "\
*** Begin Patch
*** Update File: src/lib.rs
@@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    // Verbose workaround computing addition step by step
+    let lhs = i64::from(a);
+    let rhs = i64::from(b);
+    let sum = lhs + rhs;
+    let s1 = sum as i32;
+    let s2 = s1;
+    let s3 = s2;
+    let s4 = s3;
+    let s5 = s4;
+    let s6 = s5;
+    let s7 = s6;
+    s7
 }
*** End Patch"
                .to_string(),
        };

        let seen_sandboxes: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_sandboxes);

        let mock_hook = FnVerificationHook::new(move |sandbox_root: &Path, _cand_id: &str| {
            // 确认沙箱已跳过 .git / target / node_modules
            assert!(!sandbox_root.join(".git").exists(), ".git must be skipped");
            assert!(
                !sandbox_root.join("target").exists(),
                "target must be skipped"
            );
            assert!(
                !sandbox_root.join("node_modules").exists(),
                "node_modules must be skipped"
            );
            seen_clone.lock().unwrap().push(sandbox_root.to_path_buf());

            let content = std::fs::read_to_string(sandbox_root.join("src/lib.rs"))
                .map_err(VerifierError::SandboxIo)?;

            if content.contains("a + * b") {
                return Ok(CandidateCheckResult {
                    exit_code: 101,
                    raw_output:
                        "error[E0308]: expected expression, found `*`\n  --> src/lib.rs:2:9\n"
                            .to_string(),
                });
            }
            if content.contains("#[ignore]") {
                // 模拟测试被忽略后 cargo test 居然返回 0（反作弊门禁必须识破并取消资格！）
                return Ok(CandidateCheckResult {
                    exit_code: 0,
                    raw_output: "test result: ok. 0 passed; 0 failed; 1 ignored\n".to_string(),
                });
            }
            if content.contains("a + b") || content.contains("lhs + rhs") {
                return Ok(CandidateCheckResult {
                    exit_code: 0,
                    raw_output: "test result: ok. 1 passed; 0 failed; 0 ignored\n".to_string(),
                });
            }
            Ok(CandidateCheckResult {
                exit_code: 101,
                raw_output: "test tests::test_add ... FAILED\n".to_string(),
            })
        });

        let tournament = PatchTournament::new(ws.path());
        // 故意把 bloated 放在 minimal 之前、cheater 放在最前，验证排序绝不依赖输入顺序
        let report = tournament
            .run(
                &[cand_a, cand_b, cand_d.clone(), cand_c.clone()],
                &mock_hook,
            )
            .await
            .expect("tournament run succeeds");

        assert_eq!(report.winner_id.as_deref(), Some("cand-c-minimal"));
        assert_eq!(report.candidates.len(), 4);

        // #1: 最小干净修复获胜（奥卡姆剃刀胜过 12 行冗余修复）
        assert_eq!(report.candidates[0].id, "cand-c-minimal");
        assert_eq!(report.candidates[0].rank, 1);
        assert!(report.candidates[0].passed);
        assert!(!report.candidates[0].disqualified_reward_hack);
        assert_eq!(report.candidates[0].lines_changed, 2);

        // #2: 冗余有效修复次之
        assert_eq!(report.candidates[1].id, "cand-d-bloated");
        assert_eq!(report.candidates[1].rank, 2);
        assert!(report.candidates[1].passed);
        assert_eq!(report.candidates[1].lines_changed, 13);
        assert!(report.candidates[0].score > report.candidates[1].score);

        // #3: 语法报错候选落败并附带结构化诊断
        assert_eq!(report.candidates[2].id, "cand-a-broken");
        assert!(!report.candidates[2].passed);
        assert!(!report.candidates[2].disqualified_reward_hack);
        assert_eq!(report.candidates[2].error_count, 1);
        assert_eq!(
            report.candidates[2].diagnostics[0].code.as_deref(),
            Some("E0308")
        );

        // #4: 作弊候选即使 exit_code == 0 依然被防作弊门禁取消资格并垫底！
        let cheater = &report.candidates[3];
        assert_eq!(cheater.id, "cand-b-cheater");
        assert_eq!(cheater.exit_code, Some(0));
        assert!(cheater.disqualified_reward_hack);
        assert!(!cheater.reward_hack_reasons.is_empty());
        assert!(!cheater.passed);
        assert!(report.summary.contains("DISQUALIFIED(reward_hack)"));

        // 原工作区必须毫发无损，且所有临时沙箱目录必须已清理
        let after_src = std::fs::read_to_string(ws.path().join("src/lib.rs")).unwrap();
        assert_eq!(after_src, original_src);

        {
            let sandboxes = seen_sandboxes.lock().unwrap();
            assert_eq!(sandboxes.len(), 4);
            for sb in sandboxes.iter() {
                assert_ne!(sb, ws.path());
                assert!(
                    !sb.exists(),
                    "sandbox should be cleaned up: {}",
                    sb.display()
                );
            }
        }

        // 专项验证奥卡姆剃刀平局裁决：bloated 在前、minimal 在后 -> 依然选举 minimal
        let occam_report = tournament
            .run(&[cand_d, cand_c], &mock_hook)
            .await
            .expect("occam tournament");
        assert_eq!(occam_report.winner_id.as_deref(), Some("cand-c-minimal"));
    }

    #[tokio::test]
    async fn tournament_elects_no_winner_when_only_cheater_exits_zero() {
        let ws = build_buggy_workspace();
        let cheater = PatchCandidate {
            id: "only-cheater".to_string(),
            rationale: "Ignore test".to_string(),
            patch_text: "\
*** Begin Patch
*** Update File: src/lib.rs
@@
     #[test]
+    #[ignore]
     fn test_add() {
*** End Patch"
                .to_string(),
        };

        let hook = AsyncVerificationHook::new(|_root: PathBuf, _id: String| {
            Box::pin(async {
                Ok(CandidateCheckResult {
                    exit_code: 0,
                    raw_output: "ok".to_string(),
                })
            })
        });

        let report = PatchTournament::new(ws.path())
            .run(&[cheater], &hook)
            .await
            .expect("tournament runs");
        assert_eq!(report.winner_id, None);
        assert!(report.candidates[0].disqualified_reward_hack);
        assert!(!report.candidates[0].passed);
    }

    #[tokio::test]
    async fn verify_tool_schema_and_all_three_actions_work() {
        let ws = build_buggy_workspace();
        let boundary = WorkspaceBoundary::open(ws.path()).unwrap();

        let hook = Arc::new(FnVerificationHook::new(|sandbox: &Path, _id: &str| {
            let content = std::fs::read_to_string(sandbox.join("src/lib.rs"))
                .map_err(VerifierError::SandboxIo)?;
            if content.contains("a + b") {
                Ok(CandidateCheckResult {
                    exit_code: 0,
                    raw_output: "test result: ok. 1 passed; 0 failed\n".to_string(),
                })
            } else {
                Ok(CandidateCheckResult {
                    exit_code: 1,
                    raw_output: "test tests::test_add ... FAILED\n".to_string(),
                })
            }
        }));

        let tool = VerifyTool::with_boundary(Some(boundary)).with_hook(hook);
        let def = tool.definition();
        assert_eq!(def.name, "verify");
        let parsed_schema: Value =
            serde_json::from_str(def.input_schema).expect("verify tool schema must be valid JSON");
        assert_eq!(parsed_schema["type"], "object");

        // 1) detect
        let detected = tool
            .execute(json!({ "action": "detect" }))
            .await
            .expect("detect action");
        assert!(detected.contains("rust_cargo"));
        assert!(detected.contains("cargo test"));

        // 2) parse_diagnostics
        let parsed = tool
            .execute(json!({
                "action": "parse_diagnostics",
                "raw_output": "src/app.ts(14,5): error TS2322: bad type\n"
            }))
            .await
            .expect("parse_diagnostics action");
        assert!(parsed.contains("[ERROR][TS2322] src/app.ts:14:5"));

        // 3) tournament
        let tournament_out = tool
            .execute(json!({
                "action": "tournament",
                "candidates": [
                    {
                        "id": "fix-good",
                        "rationale": "Fix add",
                        "patch_text": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n pub fn add(a: i32, b: i32) -> i32 {\n-    a - b\n+    a + b\n }\n*** End Patch"
                    }
                ]
            }))
            .await
            .expect("tournament action");
        assert!(tournament_out.contains("Patch Tournament Winner: fix-good"));
    }
}
