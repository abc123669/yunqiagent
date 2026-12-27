// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Pure-Rust Aider-style Multi-Language Symbol Graph & Personalized PageRank RepoMap.
//!
//! ## Core Design
//! 1. **Zero external C/tree-sitter dependencies**: Fast, deterministic lexical & structural
//!    scanner covering Rust, TypeScript/JavaScript, Python, Go, C/C++, Java, and SQL.
//! 2. **Exact 1-based line numbers & compact signatures**: Extracts definitions (`struct`,
//!    `enum`, `trait`, `impl`, `fn`, `class`, `interface`, `type`, `def`, `CREATE TABLE`, etc.)
//!    plus cross-file symbol references while ignoring comments, string literals, `.gitignore`
//!    entries, build/vendor directories, symlinks, and binary files.
//! 3. **Aider Edge Weighting + Personalized PageRank (PPR)**:
//!    - `× 10.0` if identifier appears in query/prompt focus terms;
//!    - `× 10.0` if identifier is `camelCase` or `snake_case` with `len >= 8`;
//!    - `× 0.1` if identifier is private (`_` prefix) or generic boilerplate defined in `> 5` files;
//!    - `× 50.0` if the referencing file belongs to the active working set (`focus_files`).
//! 4. **Binary-Search Token-Budget Packing**: Ranks `(file, definition)` pairs via PPR flow
//!    and binary-searches the largest prefix fitting `token_budget` (default `2_048`), rendering
//!    compact skeletons with `⋮` elided bodies.
//! 5. **Instant Symbol Navigation & Tool Interface**: Provides `find_symbol`, `file_outline`,
//!    and [`RepoMapTool`] implementing [`crate::tools::Tool`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compaction::estimate_text_tokens;
use crate::error::ToolError;
use crate::tools::{Tool, ToolDefinition, WorkspaceBoundary, resolve_tool_path};

/// Default token budget for rendered RepoMap skeletons.
pub const DEFAULT_REPO_MAP_TOKEN_BUDGET: usize = 2_048;

/// Hard bounds for `token_budget` accepted via `RepoMapTool`.
pub const MIN_REPO_MAP_TOKEN_BUDGET: usize = 64;
pub const MAX_REPO_MAP_TOKEN_BUDGET: usize = 32_768;

/// Static tool name (snake_case, KV-cache stable).
pub const REPO_MAP_TOOL_NAME: &str = "repo_map";

/// Static tool description (fixed prefix).
pub const REPO_MAP_DESCRIPTION: &str = "构建多语言符号图与 Personalized PageRank 仓库地图（action: map|symbol|outline）。支持 Rust/TS/JS/Python/Go/C/C++/Java/SQL，自动遵守 .gitignore，按 token_budget 二分打包紧凑骨架（⋮ 省略函数体），或即时执行跨文件符号定义与引用跳转。";

/// Compile-time JSON Schema literal (never serialized through `serde_json::Value`).
pub const REPO_MAP_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["map","symbol","outline"],"description":"操作模式：map（生成 PPR 仓库地图，默认）、symbol（跨文件查找符号定义与引用）、outline（提取单文件符号骨架）"},"path":{"type":"string","description":"目标仓库根目录或单文件路径（outline 模式），默认当前目录"},"focus_files":{"type":"array","items":{"type":"string"},"description":"当前活跃工作集文件路径（相对路径或文件名），用于 PPR 个性化加权与 50x 边权提升"},"query":{"type":"string","description":"聚焦查询词（map 模式提升相关符号 10x 权重；symbol 模式为必填符号名）"},"token_budget":{"type":"integer","description":"map 模式输出 token 预算，默认 2048（范围 64..=32768）"}},"required":[]}"#;

/// Hard caps to guarantee bounded latency on huge monorepos.
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const MAX_FILES_INDEXED: usize = 10_000;
const MAX_WALK_DEPTH: usize = 32;
const MAX_REF_LINES_PER_FILE_IDENT: usize = 16;
const MAX_SIGNATURE_CHARS: usize = 140;
const PPR_DAMPING: f64 = 0.85;
const PPR_MAX_ITERS: usize = 60;
const PPR_EPSILON: f64 = 1e-6;

/// Always-skipped directories (version control, build outputs, virtualenvs, caches).
const DEFAULT_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".hg",
    ".svn",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cargo",
];

/// Supported programming & query languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
    C,
    Cpp,
    Java,
    Sql,
}

impl Language {
    /// Detect language by file extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "mts" | "cts" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "h" => Some(Self::C),
            "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "hh" => Some(Self::Cpp),
            "java" => Some(Self::Java),
            "sql" => Some(Self::Sql),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Go => "go",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Java => "java",
            Self::Sql => "sql",
        }
    }
}

/// Extracted structural symbol category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Struct,
    Enum,
    Trait,
    Impl,
    Function,
    Method,
    Class,
    Interface,
    TypeAlias,
    Module,
    Constant,
    Table,
    View,
    Index,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Function => "fn",
            Self::Method => "method",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type",
            Self::Module => "mod",
            Self::Constant => "const",
            Self::Table => "table",
            Self::View => "view",
            Self::Index => "index",
        }
    }
}

/// A single symbol definition extracted from a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDef {
    /// Repository-relative normalized path using forward slashes.
    pub file: String,
    /// Primary identifier name.
    pub name: String,
    /// Structural symbol kind.
    pub kind: SymbolKind,
    /// Exact 1-based line number where the definition begins.
    pub line: usize,
    /// Compact normalized signature without implementation body.
    pub signature: String,
    /// Source language.
    pub language: Language,
}

/// A cross-file or intra-file reference occurrence for `find_symbol`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRefHit {
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

/// Per-file PageRank score entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRank {
    pub file: String,
    pub rank: f64,
    pub definitions: usize,
}

/// A definition paired with its PPR-derived importance score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedDefinition {
    pub def: SymbolDef,
    pub score: f64,
}

/// Request options for generating a PPR-ranked RepoMap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMapRequest {
    /// Active working set files (boosted 50x on outgoing references and PPR personalization).
    pub focus_files: Vec<String>,
    /// Optional user query / prompt text whose identifiers receive 10x edge weight.
    pub query: Option<String>,
    /// Hard upper bound on rendered map tokens (default `2_048`).
    pub token_budget: usize,
    /// If true, omit definitions located inside `focus_files` themselves (Aider chat-file mode).
    pub exclude_focus_files: bool,
}

impl Default for RepoMapRequest {
    fn default() -> Self {
        Self {
            focus_files: Vec::new(),
            query: None,
            token_budget: DEFAULT_REPO_MAP_TOKEN_BUDGET,
            exclude_focus_files: false,
        }
    }
}

/// Output of RepoMap generation and binary-search packing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoMapOutput {
    pub rendered: String,
    pub estimated_tokens: usize,
    pub token_budget: usize,
    pub total_files_indexed: usize,
    pub total_definitions_indexed: usize,
    pub included_files: usize,
    pub included_definitions: usize,
    pub file_ranks: Vec<FileRank>,
    pub ranked_definitions: Vec<RankedDefinition>,
}

/// Output of `find_symbol`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolLookupResult {
    pub query: String,
    pub definitions: Vec<SymbolDef>,
    pub references: Vec<SymbolRefHit>,
    pub total_references: usize,
}

impl SymbolLookupResult {
    /// Render concise definition + reference jump table.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Symbol lookup `{}` ({} definitions, {} references shown / {} total)\n",
            self.query,
            self.definitions.len(),
            self.references.len(),
            self.total_references
        ));
        if self.definitions.is_empty() {
            out.push_str("\nDefinitions:\n  (none)\n");
        } else {
            out.push_str("\nDefinitions:\n");
            for def in &self.definitions {
                out.push_str(&format!(
                    "  {}:L{} [{}] {}\n",
                    def.file,
                    def.line,
                    def.kind.as_str(),
                    def.signature
                ));
            }
        }
        if self.references.is_empty() {
            out.push_str("\nReferences:\n  (none)\n");
        } else {
            out.push_str("\nReferences:\n");
            for hit in &self.references {
                out.push_str(&format!("  {}:L{}: {}\n", hit.file, hit.line, hit.snippet));
            }
        }
        out
    }
}

/// Internal per-file indexed symbols and reference counts.
#[derive(Debug, Clone)]
struct IndexedFile {
    rel_path: String,
    abs_path: PathBuf,
    language: Language,
    defs: Vec<SymbolDef>,
    /// Identifier -> total reference count in this file (excluding comment/string tokens).
    ident_counts: HashMap<String, usize>,
    /// Identifier -> capped 1-based line numbers where referenced in this file.
    ident_lines: HashMap<String, Vec<usize>>,
}

/// Indexed repository symbol graph ready for PPR mapping and instant symbol lookups.
#[derive(Debug, Clone)]
pub struct RepoIndex {
    root: PathBuf,
    files: Vec<IndexedFile>,
    /// Symbol name -> deduplicated indices of files defining it.
    defines_by_symbol: HashMap<String, Vec<usize>>,
    /// Symbol name -> `(ref_file_idx, ref_count)` across indexed files.
    refs_by_symbol: HashMap<String, Vec<(usize, usize)>>,
}

impl RepoIndex {
    /// Scan a repository directory recursively and build the multi-language symbol graph.
    pub fn build(root: &Path) -> Result<Self, std::io::Error> {
        let canonical_root = canonicalize_clean(root)?;
        if !canonical_root.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                format!("repo_map root is not a directory: {}", root.display()),
            ));
        }

        let mut gitignore_stack = Vec::new();
        let mut files = Vec::new();
        walk_repo(
            &canonical_root,
            &canonical_root,
            0,
            &mut gitignore_stack,
            &mut files,
        );

        // Deterministic ordering independent of filesystem directory entry order.
        files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut defines_by_symbol: HashMap<String, Vec<usize>> = HashMap::new();
        let mut refs_by_symbol: HashMap<String, Vec<(usize, usize)>> = HashMap::new();

        for (file_idx, file) in files.iter().enumerate() {
            let mut seen_defs: HashSet<&str> = HashSet::new();
            for def in &file.defs {
                if seen_defs.insert(def.name.as_str()) {
                    defines_by_symbol
                        .entry(def.name.clone())
                        .or_default()
                        .push(file_idx);
                }
            }
        }

        // Only index references for symbols that actually have at least one definition in the repo.
        for (file_idx, file) in files.iter().enumerate() {
            for (ident, &count) in &file.ident_counts {
                if defines_by_symbol.contains_key(ident) {
                    refs_by_symbol
                        .entry(ident.clone())
                        .or_default()
                        .push((file_idx, count));
                }
            }
        }

        Ok(Self {
            root: canonical_root,
            files,
            defines_by_symbol,
            refs_by_symbol,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn definition_count(&self) -> usize {
        self.files.iter().map(|f| f.defs.len()).sum()
    }

    /// Return indexed file counts grouped by detected [`Language`].
    pub fn language_breakdown(&self) -> BTreeMap<Language, usize> {
        let mut counts = BTreeMap::new();
        for file in &self.files {
            *counts.entry(file.language).or_insert(0) += 1;
        }
        counts
    }

    /// Generate a Personalized PageRank RepoMap packed strictly within `req.token_budget`.
    pub fn build_map(&self, req: &RepoMapRequest) -> RepoMapOutput {
        let token_budget = req.token_budget.max(1);
        let total_files = self.files.len();
        let total_defs = self.definition_count();

        if total_files == 0 || total_defs == 0 {
            let rendered = format!(
                "# RepoMap ({total_files} files, {total_defs} symbols)\n(no supported source symbols found)"
            );
            let estimated_tokens = estimate_text_tokens(&rendered);
            return RepoMapOutput {
                rendered,
                estimated_tokens,
                token_budget,
                total_files_indexed: total_files,
                total_definitions_indexed: total_defs,
                included_files: 0,
                included_definitions: 0,
                file_ranks: Vec::new(),
                ranked_definitions: Vec::new(),
            };
        }

        let focus_file_indices = self.resolve_focus_file_indices(&req.focus_files);
        let focus_terms = req
            .query
            .as_deref()
            .map(extract_query_terms)
            .unwrap_or_default();

        // Directed adjacency: u -> list of (v, weight, symbol_name)
        let mut adj: Vec<Vec<(usize, f64, &str)>> = vec![Vec::new(); total_files];
        let mut out_weight_sum = vec![0.0_f64; total_files];

        for (ident, def_files) in &self.defines_by_symbol {
            let Some(ref_entries) = self.refs_by_symbol.get(ident) else {
                continue;
            };
            let definer_count = def_files.len();
            if definer_count == 0 {
                continue;
            }
            let in_focus_terms = matches_focus_terms(ident, &focus_terms);

            for &(ref_idx, ref_count) in ref_entries {
                let ref_in_working_set = focus_file_indices.contains(&ref_idx);
                let mul =
                    aider_edge_multiplier(ident, definer_count, in_focus_terms, ref_in_working_set);
                let per_target_weight =
                    mul * (ref_count.max(1) as f64).sqrt() / (definer_count as f64);

                for &def_idx in def_files {
                    if def_idx == ref_idx {
                        continue;
                    }
                    adj[ref_idx].push((def_idx, per_target_weight, ident.as_str()));
                    out_weight_sum[ref_idx] += per_target_weight;
                }
            }
        }

        // Build Personalized PageRank restart vector.
        let mut personalization = vec![1.0_f64; total_files];
        let has_focus = !focus_file_indices.is_empty() || !focus_terms.is_empty();
        if has_focus {
            for (idx, file) in self.files.iter().enumerate() {
                let mut p = 1.0_f64;
                if focus_file_indices.contains(&idx) {
                    p += 100.0;
                }
                if !focus_terms.is_empty() {
                    let path_matches = focus_terms
                        .iter()
                        .any(|t| file.rel_path.to_ascii_lowercase().contains(t.as_str()));
                    let def_matches = file
                        .defs
                        .iter()
                        .any(|d| matches_focus_terms(&d.name, &focus_terms));
                    if path_matches {
                        p += 25.0;
                    }
                    if def_matches {
                        p += 20.0;
                    }
                }
                personalization[idx] = p;
            }
        }
        let p_sum: f64 = personalization.iter().sum();
        if p_sum > 0.0 {
            for val in &mut personalization {
                *val /= p_sum;
            }
        }

        // Power iteration for Personalized PageRank.
        let mut ranks = personalization.clone();
        let mut next_ranks = vec![0.0_f64; total_files];
        for _ in 0..PPR_MAX_ITERS {
            next_ranks.fill(0.0);
            let mut dangling_mass = 0.0_f64;

            for ((&ru, &total_out), edges) in ranks.iter().zip(&out_weight_sum).zip(&adj) {
                if total_out <= 0.0 {
                    dangling_mass += PPR_DAMPING * ru;
                } else {
                    let flow = PPR_DAMPING * ru / total_out;
                    for &(v, w, _) in edges {
                        next_ranks[v] += flow * w;
                    }
                }
            }

            let teleport = (1.0 - PPR_DAMPING) + dangling_mass;
            let mut diff = 0.0_f64;
            for ((next, &prev), &p) in next_ranks.iter_mut().zip(&ranks).zip(&personalization) {
                *next += teleport * p;
                diff += (*next - prev).abs();
            }
            std::mem::swap(&mut ranks, &mut next_ranks);
            if diff < PPR_EPSILON {
                break;
            }
        }

        // Accumulate Aider-style definition rank from incoming PPR edge flow.
        let mut symbol_flow: HashMap<(usize, &str), f64> = HashMap::new();
        for ((&ru, &total_out), edges) in ranks.iter().zip(&out_weight_sum).zip(&adj) {
            if total_out <= 0.0 {
                continue;
            }
            for &(v, w, ident) in edges {
                *symbol_flow.entry((v, ident)).or_insert(0.0) += ru * (w / total_out);
            }
        }

        let mut file_ranks: Vec<FileRank> = self
            .files
            .iter()
            .enumerate()
            .map(|(idx, f)| FileRank {
                file: f.rel_path.clone(),
                rank: ranks[idx],
                definitions: f.defs.len(),
            })
            .collect();
        file_ranks.sort_by(|a, b| b.rank.total_cmp(&a.rank).then_with(|| a.file.cmp(&b.file)));

        let mut ranked_defs: Vec<RankedDefinition> = Vec::with_capacity(total_defs);
        for (file_idx, file) in self.files.iter().enumerate() {
            if req.exclude_focus_files && focus_file_indices.contains(&file_idx) {
                continue;
            }
            let file_rank = ranks[file_idx];
            for def in &file.defs {
                let definer_count = self.defines_by_symbol.get(&def.name).map_or(1, Vec::len);
                let in_focus_terms = matches_focus_terms(&def.name, &focus_terms);
                let flow_score = symbol_flow
                    .get(&(file_idx, def.name.as_str()))
                    .copied()
                    .unwrap_or(0.0);
                // Intrinsic tie-breaker/baseline for definitions without incoming cross-file edges.
                let intrinsic_mul =
                    aider_edge_multiplier(&def.name, definer_count, in_focus_terms, false);
                let intrinsic_score = file_rank * 0.01 * intrinsic_mul.min(10.0);
                ranked_defs.push(RankedDefinition {
                    def: def.clone(),
                    score: flow_score + intrinsic_score,
                });
            }
        }

        ranked_defs.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.def.file.cmp(&b.def.file))
                .then_with(|| a.def.line.cmp(&b.def.line))
                .then_with(|| a.def.name.cmp(&b.def.name))
        });

        // Binary-search largest prefix `k` whose rendered skeleton fits within `token_budget`.
        let file_rank_map: HashMap<&str, f64> = self
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.rel_path.as_str(), ranks[i]))
            .collect();

        let (best_k, rendered) =
            pack_definitions_binary_search(&ranked_defs, &file_rank_map, token_budget);
        let estimated_tokens = estimate_text_tokens(&rendered);
        let included_files = ranked_defs[..best_k]
            .iter()
            .map(|rd| rd.def.file.as_str())
            .collect::<HashSet<_>>()
            .len();

        RepoMapOutput {
            rendered,
            estimated_tokens,
            token_budget,
            total_files_indexed: total_files,
            total_definitions_indexed: total_defs,
            included_files,
            included_definitions: best_k,
            file_ranks,
            ranked_definitions: ranked_defs,
        }
    }

    /// Instant go-to-definition and cross-file reference search across the indexed repository.
    pub fn find_symbol(&self, query: &str, max_refs: usize) -> SymbolLookupResult {
        let needle = query.trim();
        if needle.is_empty() {
            return SymbolLookupResult {
                query: String::new(),
                definitions: Vec::new(),
                references: Vec::new(),
                total_references: 0,
            };
        }
        let needle_lower = needle.to_ascii_lowercase();
        let ref_cap = max_refs.clamp(1, 500);

        let mut exact_defs = Vec::new();
        let mut fuzzy_defs = Vec::new();
        for file in &self.files {
            for def in &file.defs {
                if def.name == needle {
                    exact_defs.push(def.clone());
                } else if def.name.to_ascii_lowercase().contains(&needle_lower) {
                    fuzzy_defs.push(def.clone());
                }
            }
        }
        let definitions = if !exact_defs.is_empty() {
            exact_defs
        } else {
            fuzzy_defs
        };

        let def_locations: HashSet<(&str, usize)> = definitions
            .iter()
            .map(|d| (d.file.as_str(), d.line))
            .collect();

        let target_names: HashSet<String> = if definitions.is_empty() {
            HashSet::from([needle.to_string()])
        } else {
            definitions.iter().map(|d| d.name.clone()).collect()
        };

        let mut references = Vec::new();
        let mut total_references = 0usize;

        for file in &self.files {
            let mut matched_lines: BTreeSet<usize> = BTreeSet::new();
            for name in &target_names {
                if let Some(lines) = file.ident_lines.get(name) {
                    for &ln in lines {
                        if !def_locations.contains(&(file.rel_path.as_str(), ln)) {
                            matched_lines.insert(ln);
                        }
                    }
                }
            }
            if matched_lines.is_empty() {
                continue;
            }
            total_references += matched_lines.len();

            if references.len() >= ref_cap {
                continue;
            }
            let content = fs::read_to_string(&file.abs_path).unwrap_or_default();
            let file_lines: Vec<&str> = content.lines().collect();
            for ln in matched_lines {
                if references.len() >= ref_cap {
                    break;
                }
                let snippet = file_lines
                    .get(ln.saturating_sub(1))
                    .map(|s| compact_whitespace(s.trim(), 120))
                    .unwrap_or_default();
                references.push(SymbolRefHit {
                    file: file.rel_path.clone(),
                    line: ln,
                    snippet,
                });
            }
        }

        SymbolLookupResult {
            query: needle.to_string(),
            definitions,
            references,
            total_references,
        }
    }

    /// Render compact skeleton outline for a specific file in the index.
    pub fn file_outline(&self, target: &str) -> Option<String> {
        let norm = normalize_rel_path(target);
        let file = self.files.iter().find(|f| {
            f.rel_path == norm
                || f.rel_path.ends_with(&format!("/{norm}"))
                || f.abs_path.to_string_lossy().replace('\\', "/") == norm
        })?;
        Some(render_single_file_outline(&file.rel_path, &file.defs))
    }

    fn resolve_focus_file_indices(&self, focus_files: &[String]) -> HashSet<usize> {
        let mut out = HashSet::new();
        for raw in focus_files {
            let norm = normalize_rel_path(raw);
            if norm.is_empty() {
                continue;
            }
            for (idx, file) in self.files.iter().enumerate() {
                if file.rel_path == norm
                    || file.rel_path.ends_with(&format!("/{norm}"))
                    || file.abs_path.to_string_lossy().replace('\\', "/") == norm
                {
                    out.insert(idx);
                }
            }
        }
        out
    }
}

/// Convenience wrapper to index a repository and generate a RepoMap in one call.
pub fn build_repo_map(root: &Path, req: &RepoMapRequest) -> Result<RepoMapOutput, std::io::Error> {
    let index = RepoIndex::build(root)?;
    Ok(index.build_map(req))
}

/// Convenience wrapper to index a repository and find symbol definitions & references.
pub fn find_symbol(root: &Path, query: &str) -> Result<SymbolLookupResult, std::io::Error> {
    let index = RepoIndex::build(root)?;
    Ok(index.find_symbol(query, 50))
}

/// Parse a single source file directly and render its skeleton outline with `⋮` elided bodies.
pub fn outline_single_file(path: &Path) -> Result<String, std::io::Error> {
    let language = Language::from_path(path).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsupported language for outline: {}", path.display()),
        )
    })?;
    let bytes = fs::read(path)?;
    if is_binary_bytes(&bytes) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "cannot outline binary file",
        ));
    }
    let content = String::from_utf8_lossy(&bytes);
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    let (defs, _, _) = scan_source_file(&label, language, &content);
    Ok(render_single_file_outline(&label, &defs))
}

/// Exact Aider edge-weight multiplier formula.
///
/// - `× 10.0` if identifier appears in query/prompt focus terms
/// - `× 10.0` if `camelCase` or `snake_case` with `len >= 8`
/// - `× 0.1` if private (`_` prefix) or generic boilerplate defined in `> 5` files
/// - `× 50.0` if referencing file is in active working set
pub fn aider_edge_multiplier(
    ident: &str,
    definer_file_count: usize,
    in_focus_terms: bool,
    ref_in_working_set: bool,
) -> f64 {
    let mut mul = 1.0_f64;
    if in_focus_terms {
        mul *= 10.0;
    }
    if is_descriptive_identifier(ident) {
        mul *= 10.0;
    }
    if ident.starts_with('_') || definer_file_count > 5 {
        mul *= 0.1;
    }
    if ref_in_working_set {
        mul *= 50.0;
    }
    mul
}

/// Returns true if `ident` is `camelCase` (mixed ASCII upper+lower) or `snake_case` (contains `_`)
/// with length `>= 8` (and does not begin with `_`, which is private).
pub fn is_descriptive_identifier(ident: &str) -> bool {
    if ident.len() < 8 || ident.starts_with('_') {
        return false;
    }
    let is_snake = ident.contains('_') && ident.chars().any(|c| c.is_ascii_alphanumeric());
    let has_upper = ident.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = ident.chars().any(|c| c.is_ascii_lowercase());
    is_snake || (has_upper && has_lower)
}

fn pack_definitions_binary_search(
    ranked_defs: &[RankedDefinition],
    file_rank_map: &HashMap<&str, f64>,
    token_budget: usize,
) -> (usize, String) {
    if ranked_defs.is_empty() {
        return (0, String::new());
    }

    let mut lo = 0usize;
    let mut hi = ranked_defs.len();
    let mut best_k = 0usize;
    let mut best_text = String::new();

    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = render_ranked_skeleton(&ranked_defs[..mid], file_rank_map);
        let tokens = estimate_text_tokens(&candidate);
        if tokens <= token_budget {
            best_k = mid;
            best_text = candidate;
            if mid == ranked_defs.len() {
                break;
            }
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }

    if best_k == 0 {
        // Even a single definition exceeded a very tiny budget: emit clipped top entry within budget.
        let one = render_ranked_skeleton(&ranked_defs[..1], file_rank_map);
        let clipped = clip_to_token_budget(&one, token_budget);
        return (usize::from(!clipped.is_empty()), clipped);
    }

    (best_k, best_text)
}

fn render_ranked_skeleton(
    slice: &[RankedDefinition],
    file_rank_map: &HashMap<&str, f64>,
) -> String {
    if slice.is_empty() {
        return String::new();
    }

    // Group definitions by file while tracking best definition score per file.
    let mut grouped: BTreeMap<&str, (f64, Vec<&SymbolDef>)> = BTreeMap::new();
    for rd in slice {
        let entry = grouped
            .entry(rd.def.file.as_str())
            .or_insert_with(|| (rd.score, Vec::new()));
        if rd.score > entry.0 {
            entry.0 = rd.score;
        }
        entry.1.push(&rd.def);
    }

    let mut files_ordered: Vec<(&str, f64, Vec<&SymbolDef>)> = grouped
        .into_iter()
        .map(|(file, (top_def_score, mut defs))| {
            defs.sort_by_key(|d| d.line);
            defs.dedup_by(|a, b| a.line == b.line && a.name == b.name);
            let file_rank = file_rank_map.get(file).copied().unwrap_or(0.0);
            (file, top_def_score + file_rank * 1e-4, defs)
        })
        .collect();

    files_ordered.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut out = String::new();
    for (idx, (file, _, defs)) in files_ordered.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(file);
        out.push_str(":\n");
        let mut prev_line: Option<usize> = None;
        for def in defs {
            match prev_line {
                None if def.line > 1 => out.push_str("⋮\n"),
                Some(prev) if def.line > prev + 1 => out.push_str("⋮\n"),
                _ => {}
            }
            out.push_str(&format!("L{}: {}\n", def.line, def.signature));
            prev_line = Some(def.line);
        }
        out.push_str("⋮\n");
    }
    out
}

fn render_single_file_outline(label: &str, defs: &[SymbolDef]) -> String {
    if defs.is_empty() {
        return format!("{label}:\n(no symbols found)\n");
    }
    let mut ordered: Vec<&SymbolDef> = defs.iter().collect();
    ordered.sort_by_key(|d| d.line);
    let mut out = format!("{label}:\n");
    let mut prev_line: Option<usize> = None;
    for def in ordered {
        match prev_line {
            None if def.line > 1 => out.push_str("⋮\n"),
            Some(prev) if def.line > prev + 1 => out.push_str("⋮\n"),
            _ => {}
        }
        out.push_str(&format!("L{}: {}\n", def.line, def.signature));
        prev_line = Some(def.line);
    }
    out.push_str("⋮\n");
    out
}

fn clip_to_token_budget(text: &str, token_budget: usize) -> String {
    if estimate_text_tokens(text) <= token_budget {
        return text.to_string();
    }
    let char_indices: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0usize;
    let mut hi = char_indices.len();
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let byte_end = if mid == char_indices.len() {
            text.len()
        } else {
            char_indices[mid]
        };
        let slice = &text[..byte_end];
        if estimate_text_tokens(slice) <= token_budget {
            best = byte_end;
            if mid == char_indices.len() {
                break;
            }
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    text[..best].to_string()
}

// ═══════════════════════════════════════════════════════════════
//  RepoMapTool (implements crate::tools::Tool)
// ═══════════════════════════════════════════════════════════════

/// Agent tool exposing RepoMap generation, cross-file symbol lookup, and single-file outlines.
#[derive(Debug, Clone, Default)]
pub struct RepoMapTool {
    boundary: Option<WorkspaceBoundary>,
}

impl RepoMapTool {
    pub fn new() -> Self {
        Self { boundary: None }
    }

    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self { boundary }
    }
}

#[async_trait]
impl Tool for RepoMapTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: REPO_MAP_TOOL_NAME,
            description: REPO_MAP_DESCRIPTION,
            input_schema: REPO_MAP_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("map")
            .trim()
            .to_ascii_lowercase();

        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let resolved_path = resolve_tool_path(self.boundary.as_ref(), raw_path)?;

        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let focus_files: Vec<String> = args
            .get("focus_files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let token_budget = args
            .get("token_budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(MIN_REPO_MAP_TOKEN_BUDGET, MAX_REPO_MAP_TOKEN_BUDGET))
            .unwrap_or(DEFAULT_REPO_MAP_TOKEN_BUDGET);

        match action.as_str() {
            "map" => {
                let req = RepoMapRequest {
                    focus_files,
                    query,
                    token_budget,
                    exclude_focus_files: false,
                };
                tokio::task::spawn_blocking(move || build_repo_map(&resolved_path, &req))
                    .await
                    .map_err(|e| ToolError::Other(format!("repo_map task failed: {e}")))?
                    .map(|out| {
                        format!(
                            "# RepoMap ({}/{} files, {}/{} symbols, ~{}/{} tokens)\n{}",
                            out.included_files,
                            out.total_files_indexed,
                            out.included_definitions,
                            out.total_definitions_indexed,
                            out.estimated_tokens,
                            out.token_budget,
                            out.rendered
                        )
                    })
                    .map_err(ToolError::Io)
            }
            "symbol" => {
                let sym = query.ok_or(ToolError::MissingArgument("query"))?;
                tokio::task::spawn_blocking(move || find_symbol(&resolved_path, &sym))
                    .await
                    .map_err(|e| ToolError::Other(format!("repo_map symbol task failed: {e}")))?
                    .map(|res| res.render())
                    .map_err(ToolError::Io)
            }
            "outline" => {
                let target_query = query;
                let confined_target = if resolved_path.is_file() {
                    Some(resolved_path.clone())
                } else if let Some(ref rel) = target_query {
                    let joined = resolved_path.join(rel);
                    let confined = match self.boundary.as_ref() {
                        Some(b) => b
                            .confine(&joined)
                            .map_err(|err| ToolError::PathOutOfBounds(err.to_string()))?,
                        None => joined,
                    };
                    Some(confined)
                } else {
                    None
                };

                tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
                    if let Some(candidate) = confined_target {
                        if candidate.is_file() {
                            return outline_single_file(&candidate).map_err(ToolError::Io);
                        }
                        if let Some(rel) = target_query {
                            let idx = RepoIndex::build(&resolved_path).map_err(ToolError::Io)?;
                            return idx.file_outline(&rel).ok_or_else(|| {
                                ToolError::Other(format!("file not found in index: {rel}"))
                            });
                        }
                    }
                    Err(ToolError::InvalidArguments(
                        "outline 模式需要 path 指向具体源码文件，或提供 query 作为相对文件路径"
                            .into(),
                    ))
                })
                .await
                .map_err(|e| ToolError::Other(format!("repo_map outline task failed: {e}")))?
            }
            other => Err(ToolError::InvalidArguments(format!(
                "不支持的 action `{other}`，可选值: map | symbol | outline"
            ))),
        }
    }
}

// ═══════════════════════════════════════════════════════════════
//  Filesystem Traversal & .gitignore Matching
// ═══════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
struct GitIgnoreRule {
    base_rel: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

fn parse_gitignore(base_rel: &str, content: &str) -> Vec<GitIgnoreRule> {
    let mut rules = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, rest) = match line.strip_prefix('!') {
            Some(r) => (true, r.trim()),
            None => (false, line),
        };
        if rest.is_empty() {
            continue;
        }
        let (dir_only, rest) = match rest.strip_suffix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (leading_slash, rest) = match rest.strip_prefix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        if rest.is_empty() {
            continue;
        }
        let anchored = leading_slash || rest.contains('/');
        rules.push(GitIgnoreRule {
            base_rel: base_rel.to_string(),
            pattern: rest.replace('\\', "/"),
            negated,
            dir_only,
            anchored,
        });
    }
    rules
}

fn is_gitignored(rules: &[GitIgnoreRule], rel_path: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let local_rel = if rule.base_rel.is_empty() {
            rel_path
        } else if let Some(stripped) = rel_path.strip_prefix(&format!("{}/", rule.base_rel)) {
            stripped
        } else {
            continue;
        };

        let matched = if rule.anchored {
            glob_match(&rule.pattern, local_rel)
        } else {
            let file_name = local_rel.rsplit('/').next().unwrap_or(local_rel);
            glob_match(&rule.pattern, file_name)
                || glob_match(&rule.pattern, local_rel)
                || local_rel
                    .split('/')
                    .any(|seg| glob_match(&rule.pattern, seg))
        };

        if matched {
            ignored = !rule.negated;
        }
    }
    ignored
}

fn walk_repo(
    root: &Path,
    dir: &Path,
    depth: usize,
    gitignore_rules: &mut Vec<GitIgnoreRule>,
    out_files: &mut Vec<IndexedFile>,
) {
    if depth > MAX_WALK_DEPTH || out_files.len() >= MAX_FILES_INDEXED {
        return;
    }

    let base_rel = relative_normalized(root, dir);
    let prev_rule_len = gitignore_rules.len();
    let ignore_file = dir.join(".gitignore");
    if ignore_file.is_file()
        && let Ok(content) = fs::read_to_string(&ignore_file)
    {
        gitignore_rules.extend(parse_gitignore(&base_rel, &content));
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        gitignore_rules.truncate(prev_rule_len);
        return;
    };

    let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);

    for entry in entries {
        if out_files.len() >= MAX_FILES_INDEXED {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks to avoid cycles and workspace escape.
        if file_type.is_symlink() {
            continue;
        }

        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        let rel_path = relative_normalized(root, &path);

        if file_type.is_dir() {
            if DEFAULT_SKIP_DIRS.contains(&name_str) {
                continue;
            }
            if is_gitignored(gitignore_rules, &rel_path, true) {
                continue;
            }
            walk_repo(root, &path, depth + 1, gitignore_rules, out_files);
        } else if file_type.is_file() {
            let Some(language) = Language::from_path(&path) else {
                continue;
            };
            if is_gitignored(gitignore_rules, &rel_path, false) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if is_binary_bytes(&bytes) {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes);
            let (defs, ident_counts, ident_lines) = scan_source_file(&rel_path, language, &content);
            out_files.push(IndexedFile {
                rel_path,
                abs_path: path,
                language,
                defs,
                ident_counts,
                ident_lines,
            });
        }
    }

    gitignore_rules.truncate(prev_rule_len);
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    bytes[..probe_len].contains(&0)
}

fn canonicalize_clean(path: &Path) -> Result<PathBuf, std::io::Error> {
    let canon = fs::canonicalize(path)?;
    Ok(strip_windows_verbatim(canon))
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn relative_normalized(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

// ═══════════════════════════════════════════════════════════════
//  Multi-Language Structural & Reference Scanner
// ═══════════════════════════════════════════════════════════════

type ScanResult = (
    Vec<SymbolDef>,
    HashMap<String, usize>,
    HashMap<String, Vec<usize>>,
);

fn scan_source_file(rel_path: &str, language: Language, content: &str) -> ScanResult {
    let raw_lines: Vec<&str> = content.lines().collect();
    let stripped_lines = strip_comments_and_strings(&raw_lines, language);

    let mut defs = Vec::new();
    let mut ident_counts: HashMap<String, usize> = HashMap::new();
    let mut ident_lines: HashMap<String, Vec<usize>> = HashMap::new();

    let mut brace_depth: usize = 0;

    for (idx, code_line) in stripped_lines.iter().enumerate() {
        let line_no = idx + 1;
        let code = code_line.as_str();
        let trimmed = code.trim();

        if !trimmed.is_empty() {
            // Extract identifiers for cross-file reference graph.
            for ident in extract_identifiers(code, language) {
                *ident_counts.entry(ident.to_string()).or_insert(0) += 1;
                let lines_vec = ident_lines.entry(ident.to_string()).or_default();
                if lines_vec.len() < MAX_REF_LINES_PER_FILE_IDENT
                    && lines_vec.last().copied() != Some(line_no)
                {
                    lines_vec.push(line_no);
                }
            }

            // Extract structural definitions.
            let maybe_def = match language {
                Language::Rust => {
                    extract_rust_def(rel_path, idx, &raw_lines, &stripped_lines, brace_depth)
                }
                Language::TypeScript | Language::JavaScript => extract_ts_js_def(
                    rel_path,
                    language,
                    idx,
                    &raw_lines,
                    &stripped_lines,
                    brace_depth,
                ),
                Language::Python => extract_python_def(rel_path, idx, &raw_lines, &stripped_lines),
                Language::Go => extract_go_def(rel_path, idx, &raw_lines, &stripped_lines),
                Language::C | Language::Cpp => extract_c_cpp_def(
                    rel_path,
                    language,
                    idx,
                    &raw_lines,
                    &stripped_lines,
                    brace_depth,
                ),
                Language::Java => {
                    extract_java_def(rel_path, idx, &raw_lines, &stripped_lines, brace_depth)
                }
                Language::Sql => extract_sql_def(rel_path, idx, &raw_lines, &stripped_lines),
            };
            if let Some(def) = maybe_def {
                defs.push(def);
            }
        }

        // Track brace depth for distinguishing top-level vs nested methods.
        for ch in code.chars() {
            match ch {
                '{' => brace_depth = brace_depth.saturating_add(1),
                '}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    (defs, ident_counts, ident_lines)
}

/// Strip comments and string literals per language while preserving line alignment 1:1.
fn strip_comments_and_strings(lines: &[&str], language: Language) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut in_block_comment = false;
    let mut python_triple: Option<char> = None;

    for &line in lines {
        let mut clean = String::with_capacity(line.len());
        let chars: Vec<char> = line.chars().collect();
        let n = chars.len();
        let mut i = 0;

        while i < n {
            let ch = chars[i];
            let next = chars.get(i + 1).copied();

            if language == Language::Python {
                if let Some(quote) = python_triple {
                    if ch == quote
                        && chars.get(i + 1) == Some(&quote)
                        && chars.get(i + 2) == Some(&quote)
                    {
                        python_triple = None;
                        i += 3;
                        clean.push(' ');
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if ch == '#' {
                    break;
                }
                if (ch == '"' || ch == '\'')
                    && chars.get(i + 1) == Some(&ch)
                    && chars.get(i + 2) == Some(&ch)
                {
                    python_triple = Some(ch);
                    i += 3;
                    clean.push(' ');
                    continue;
                }
                if ch == '"' || ch == '\'' {
                    i = skip_quoted_string(&chars, i, ch);
                    clean.push(' ');
                    continue;
                }
                clean.push(ch);
                i += 1;
                continue;
            }

            if in_block_comment {
                if ch == '*' && next == Some('/') {
                    in_block_comment = false;
                    i += 2;
                    clean.push(' ');
                } else {
                    i += 1;
                }
                continue;
            }

            if language == Language::Sql {
                if ch == '-' && next == Some('-') {
                    break;
                }
                if ch == '/' && next == Some('*') {
                    in_block_comment = true;
                    i += 2;
                    clean.push(' ');
                    continue;
                }
                if ch == '\'' {
                    i = skip_sql_single_quoted(&chars, i);
                    clean.push(' ');
                    continue;
                }
                clean.push(ch);
                i += 1;
                continue;
            }

            // C-family / Rust / TS / JS / Go / Java
            if ch == '/' && next == Some('/') {
                break;
            }
            if ch == '/' && next == Some('*') {
                in_block_comment = true;
                i += 2;
                clean.push(' ');
                continue;
            }
            if ch == '"'
                || (matches!(
                    language,
                    Language::TypeScript | Language::JavaScript | Language::Go
                ) && ch == '`')
            {
                i = skip_quoted_string(&chars, i, ch);
                clean.push(' ');
                continue;
            }
            if ch == '\'' {
                if language == Language::Rust {
                    // Distinguish Rust char literal ('a', '\n') from lifetimes ('a, 'static).
                    if let Some(end) = rust_char_literal_end(&chars, i) {
                        i = end;
                        clean.push(' ');
                        continue;
                    }
                } else {
                    i = skip_quoted_string(&chars, i, '\'');
                    clean.push(' ');
                    continue;
                }
            }

            clean.push(ch);
            i += 1;
        }

        out.push(clean);
    }

    out
}

fn skip_quoted_string(chars: &[char], start: usize, quote: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn skip_sql_single_quoted(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\'' {
            if chars.get(i + 1) == Some(&'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn rust_char_literal_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start + 1) == Some(&'\\') {
        let mut i = start + 2;
        while i < chars.len() && i <= start + 10 {
            if chars[i] == '\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        None
    } else if chars.get(start + 2) == Some(&'\'') {
        Some(start + 3)
    } else {
        None
    }
}

fn extract_rust_def(
    rel_path: &str,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
    brace_depth: usize,
) -> Option<SymbolDef> {
    let line = stripped_lines[idx].trim();
    if line.starts_with('#') || line.starts_with("use ") || line.starts_with("pub use ") {
        return None;
    }

    let mut rest = strip_rust_visibility(line);
    // Strip optional modifiers in order.
    loop {
        if let Some(r) = rest.strip_prefix("default ") {
            rest = r.trim_start();
        } else if let Some(r) = rest.strip_prefix("unsafe ") {
            rest = r.trim_start();
        } else if let Some(r) = rest.strip_prefix("async ") {
            rest = r.trim_start();
        } else if let Some(r) = rest.strip_prefix("const ") {
            // Disambiguate `const fn` vs `const NAME: Type`.
            if r.trim_start().starts_with("fn ") || r.trim_start().starts_with("unsafe ") {
                rest = r.trim_start();
            } else {
                break;
            }
        } else if let Some(r) = rest.strip_prefix("extern ") {
            let trimmed = r.trim_start();
            // Strip optional ABI token if present (already blanked if string literal).
            rest = trimmed;
        } else {
            break;
        }
    }

    let (kind, name) = if let Some(after) = rest.strip_prefix("struct ") {
        (SymbolKind::Struct, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("enum ") {
        (SymbolKind::Enum, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("trait ") {
        (SymbolKind::Trait, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("fn ") {
        let kind = if brace_depth > 0 {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        (kind, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("type ") {
        if brace_depth > 1 {
            return None;
        }
        (SymbolKind::TypeAlias, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("mod ") {
        if brace_depth > 0 {
            return None;
        }
        (SymbolKind::Module, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("impl")
        && after
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '<')
    {
        let name = extract_rust_impl_target(after)?;
        (SymbolKind::Impl, name)
    } else if let Some(after) = rest.strip_prefix("const ") {
        if brace_depth > 1 {
            return None;
        }
        let ident = first_ident(after)?;
        if !ident.chars().any(|c| c.is_ascii_uppercase()) {
            return None;
        }
        (SymbolKind::Constant, ident)
    } else if let Some(after) = rest.strip_prefix("static ") {
        if brace_depth > 0 {
            return None;
        }
        let after = after.strip_prefix("mut ").unwrap_or(after);
        let ident = first_ident(after)?;
        (SymbolKind::Constant, ident)
    } else {
        let after = rest.strip_prefix("macro_rules!")?;
        (SymbolKind::Function, first_ident(after.trim_start())?)
    };

    let signature = collect_signature_until_body(raw_lines, idx, &['{', ';']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language: Language::Rust,
    })
}

fn strip_rust_visibility(s: &str) -> &str {
    let trimmed = s.trim_start();
    if let Some(after_pub) = trimmed.strip_prefix("pub") {
        if let Some(after_space) = after_pub.strip_prefix(' ') {
            return after_space.trim_start();
        }
        if let Some(after_paren) = after_pub.strip_prefix('(')
            && let Some(close) = after_paren.find(')')
        {
            return after_paren[close + 1..].trim_start();
        }
    }
    trimmed
}

fn extract_rust_impl_target(after_impl: &str) -> Option<String> {
    let header = after_impl.split('{').next().unwrap_or(after_impl);
    let header = header.split(" where ").next().unwrap_or(header).trim();
    // Skip leading generic parameters `impl<T: Foo> ...`.
    let body = skip_leading_angle_brackets(header).trim();
    // If `Trait for TargetType`, take TargetType.
    let target_part = if let Some((_, right)) = body.split_once(" for ") {
        right.trim()
    } else {
        body
    };
    // Strip path qualifiers like `crate::foo::MyType<T>` -> `MyType`.
    let before_generics = target_part.split('<').next().unwrap_or(target_part).trim();
    let last_seg = before_generics
        .rsplit("::")
        .next()
        .unwrap_or(before_generics);
    first_ident(last_seg)
}

fn skip_leading_angle_brackets(s: &str) -> &str {
    let trimmed = s.trim_start();
    if !trimmed.starts_with('<') {
        return trimmed;
    }
    let mut depth = 0usize;
    for (byte_idx, ch) in trimmed.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &trimmed[byte_idx + 1..];
                }
            }
            _ => {}
        }
    }
    trimmed
}

fn extract_ts_js_def(
    rel_path: &str,
    language: Language,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
    brace_depth: usize,
) -> Option<SymbolDef> {
    let line = stripped_lines[idx].trim();
    if line.starts_with("import ") || line.starts_with("return ") {
        return None;
    }

    let mut rest = line;
    for prefix in ["export ", "default ", "declare ", "abstract ", "async "] {
        if let Some(r) = rest.strip_prefix(prefix) {
            rest = r.trim_start();
        }
    }

    let (kind, name) = if let Some(after) = rest.strip_prefix("class ") {
        (SymbolKind::Class, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("interface ") {
        (SymbolKind::Interface, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("type ") {
        let ident = first_ident(after)?;
        if !after.contains('=') {
            return None;
        }
        (SymbolKind::TypeAlias, ident)
    } else if let Some(after) = rest.strip_prefix("enum ") {
        (SymbolKind::Enum, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("function ") {
        let after = after.trim_start_matches('*').trim_start();
        (SymbolKind::Function, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("const ") {
        if brace_depth > 0 {
            return None;
        }
        let ident = first_ident(after)?;
        if after.contains("=>") || after.contains("function") {
            (SymbolKind::Function, ident)
        } else if line.starts_with("export ") {
            (SymbolKind::Constant, ident)
        } else {
            return None;
        }
    } else if brace_depth == 1 {
        // Class method inside top-level class body.
        let mut m = line;
        for kw in [
            "public ",
            "private ",
            "protected ",
            "static ",
            "readonly ",
            "override ",
            "async ",
            "get ",
            "set ",
        ] {
            if let Some(r) = m.strip_prefix(kw) {
                m = r.trim_start();
            }
        }
        let ident = first_ident(m)?;
        if is_control_keyword(&ident) || ident == "constructor" {
            return None;
        }
        let after_ident = m[ident.len()..].trim_start();
        let after_generics = skip_leading_angle_brackets(after_ident).trim_start();
        if !after_generics.starts_with('(') || !line.contains('{') {
            return None;
        }
        (SymbolKind::Method, ident)
    } else {
        return None;
    };

    let signature = collect_signature_until_body(raw_lines, idx, &['{', ';']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language,
    })
}

fn extract_python_def(
    rel_path: &str,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
) -> Option<SymbolDef> {
    let raw = stripped_lines[idx].as_str();
    let indent = raw.len() - raw.trim_start().len();
    let trimmed = raw.trim();

    let (kind, name) = if let Some(after) = trimmed.strip_prefix("class ") {
        (SymbolKind::Class, first_ident(after)?)
    } else {
        let after = trimmed
            .strip_prefix("async def ")
            .or_else(|| trimmed.strip_prefix("def "))?;
        let kind = if indent > 0 {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        (kind, first_ident(after)?)
    };

    let signature = collect_signature_until_body(raw_lines, idx, &[':']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language: Language::Python,
    })
}

fn extract_go_def(
    rel_path: &str,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
) -> Option<SymbolDef> {
    let trimmed = stripped_lines[idx].trim();

    let (kind, name) = if let Some(after) = trimmed.strip_prefix("type ") {
        let after = after.trim_start();
        let ident = first_ident(after)?;
        let rest = after[ident.len()..].trim_start();
        let kind = if rest.starts_with("struct") {
            SymbolKind::Struct
        } else if rest.starts_with("interface") {
            SymbolKind::Interface
        } else {
            SymbolKind::TypeAlias
        };
        (kind, ident)
    } else {
        let after = trimmed.strip_prefix("func ")?.trim_start();
        if after.starts_with('(') {
            let close = after.find(')')?;
            let method_part = after[close + 1..].trim_start();
            (SymbolKind::Method, first_ident(method_part)?)
        } else {
            (SymbolKind::Function, first_ident(after)?)
        }
    };

    let signature = collect_signature_until_body(raw_lines, idx, &['{']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language: Language::Go,
    })
}

fn extract_c_cpp_def(
    rel_path: &str,
    language: Language,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
    brace_depth: usize,
) -> Option<SymbolDef> {
    let trimmed = stripped_lines[idx].trim();
    if trimmed.starts_with('#') || trimmed.is_empty() {
        return None;
    }

    let rest = if let Some(after_tpl) = trimmed.strip_prefix("template") {
        skip_leading_angle_brackets(after_tpl.trim_start()).trim_start()
    } else {
        trimmed
    };

    let (kind, name) = if let Some(after) = rest.strip_prefix("struct ") {
        if trimmed.ends_with(';') && !trimmed.contains('{') {
            return None;
        }
        (SymbolKind::Struct, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("class ") {
        if trimmed.ends_with(';') && !trimmed.contains('{') {
            return None;
        }
        (SymbolKind::Class, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("enum ") {
        let after = after.strip_prefix("class ").unwrap_or(after);
        (SymbolKind::Enum, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("namespace ") {
        (SymbolKind::Module, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("using ") {
        if !after.contains('=') {
            return None;
        }
        (SymbolKind::TypeAlias, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("typedef ") {
        let before_semi = after.trim_end_matches(';').trim();
        let ident = last_ident(before_semi)?;
        (SymbolKind::TypeAlias, ident)
    } else if brace_depth <= 1 && trimmed.contains('(') && !trimmed.ends_with(';') {
        // Heuristic for top-level C/C++ function or inline class method definition.
        let before_paren = trimmed.split('(').next()?.trim();
        if before_paren.is_empty() || before_paren.contains('=') {
            return None;
        }
        let raw_name = before_paren
            .rsplit("::")
            .next()
            .unwrap_or(before_paren)
            .trim();
        let ident = last_ident(raw_name)?;
        if is_control_keyword(&ident) {
            return None;
        }
        // Require a return type token before the function name (unless destructor/constructor skipped).
        let has_return_type = before_paren.contains(char::is_whitespace);
        if !has_return_type {
            return None;
        }
        // Confirm `{` appears on this line or the very next non-empty line.
        let has_brace = trimmed.contains('{')
            || stripped_lines
                .get(idx + 1)
                .is_some_and(|next| next.trim().starts_with('{'));
        if !has_brace {
            return None;
        }
        let kind = if brace_depth == 0 {
            SymbolKind::Function
        } else {
            SymbolKind::Method
        };
        (kind, ident)
    } else {
        return None;
    };

    let signature = collect_signature_until_body(raw_lines, idx, &['{', ';']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language,
    })
}

fn extract_java_def(
    rel_path: &str,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
    brace_depth: usize,
) -> Option<SymbolDef> {
    let trimmed = stripped_lines[idx].trim();
    if trimmed.starts_with("import ") || trimmed.starts_with("package ") || trimmed.starts_with('@')
    {
        return None;
    }

    let mut rest = trimmed;
    loop {
        let mut matched = false;
        for kw in [
            "public ",
            "protected ",
            "private ",
            "static ",
            "final ",
            "abstract ",
            "synchronized ",
            "sealed ",
            "non-sealed ",
            "default ",
        ] {
            if let Some(r) = rest.strip_prefix(kw) {
                rest = r.trim_start();
                matched = true;
            }
        }
        if !matched {
            break;
        }
    }

    let (kind, name) = if let Some(after) = rest.strip_prefix("class ") {
        (SymbolKind::Class, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("record ") {
        (SymbolKind::Class, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("interface ") {
        (SymbolKind::Interface, first_ident(after)?)
    } else if let Some(after) = rest.strip_prefix("enum ") {
        (SymbolKind::Enum, first_ident(after)?)
    } else if brace_depth == 1 && rest.contains('(') && (rest.contains('{') || rest.ends_with(';'))
    {
        let before_paren = rest.split('(').next()?.trim();
        if before_paren.contains('=') || !before_paren.contains(char::is_whitespace) {
            return None;
        }
        let ident = last_ident(before_paren)?;
        if is_control_keyword(&ident) {
            return None;
        }
        (SymbolKind::Method, ident)
    } else {
        return None;
    };

    let signature = collect_signature_until_body(raw_lines, idx, &['{', ';']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language: Language::Java,
    })
}

fn extract_sql_def(
    rel_path: &str,
    idx: usize,
    raw_lines: &[&str],
    stripped_lines: &[String],
) -> Option<SymbolDef> {
    let trimmed = stripped_lines[idx].trim();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("CREATE ") {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }

    let mut pos = 1usize; // skip CREATE
    // Skip OR REPLACE, TEMP / TEMPORARY, UNIQUE, MATERIALIZED
    while pos < tokens.len() {
        let u = tokens[pos].to_ascii_uppercase();
        if matches!(
            u.as_str(),
            "OR" | "REPLACE"
                | "TEMP"
                | "TEMPORARY"
                | "UNIQUE"
                | "MATERIALIZED"
                | "GLOBAL"
                | "LOCAL"
        ) {
            pos += 1;
        } else {
            break;
        }
    }

    let kind_tok = tokens.get(pos)?.to_ascii_uppercase();
    let kind = match kind_tok.as_str() {
        "TABLE" => SymbolKind::Table,
        "VIEW" => SymbolKind::View,
        "INDEX" => SymbolKind::Index,
        "FUNCTION" | "PROCEDURE" => SymbolKind::Function,
        _ => return None,
    };
    pos += 1;

    // Skip IF NOT EXISTS / CONCURRENTLY
    while pos < tokens.len() {
        let u = tokens[pos].to_ascii_uppercase();
        if matches!(u.as_str(), "IF" | "NOT" | "EXISTS" | "CONCURRENTLY") {
            pos += 1;
        } else {
            break;
        }
    }

    let raw_name = *tokens.get(pos)?;
    let before_paren = raw_name.split('(').next().unwrap_or(raw_name);
    let last_seg = before_paren.rsplit('.').next().unwrap_or(before_paren);
    let cleaned = last_seg.trim_matches(['"', '`', '[', ']', ';']);
    let name = first_ident(cleaned)?;

    let signature = collect_signature_until_body(raw_lines, idx, &['(', ';']);
    Some(SymbolDef {
        file: rel_path.to_string(),
        name,
        kind,
        line: idx + 1,
        signature,
        language: Language::Sql,
    })
}

fn collect_signature_until_body(
    raw_lines: &[&str],
    start_idx: usize,
    stop_chars: &[char],
) -> String {
    let mut combined = String::new();
    let max_idx = (start_idx + 4).min(raw_lines.len());
    for (offset, &raw) in raw_lines[start_idx..max_idx].iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            break;
        }
        if offset > 0 {
            combined.push(' ');
        }
        if let Some(pos) = trimmed.find(|c| stop_chars.contains(&c)) {
            let head = trimmed[..pos].trim_end();
            combined.push_str(head);
            break;
        }
        combined.push_str(trimmed);
    }
    compact_whitespace(combined.trim(), MAX_SIGNATURE_CHARS)
}

fn compact_whitespace(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars));
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space && count > 0 {
                if count >= max_chars {
                    break;
                }
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= max_chars {
                out.push('…');
                break;
            }
            out.push(ch);
            count += 1;
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

fn first_ident(s: &str) -> Option<String> {
    let trimmed = s.trim_start();
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut out = String::new();
    out.push(first);
    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            break;
        }
    }
    Some(out)
}

fn last_ident(s: &str) -> Option<String> {
    let mut best: Option<String> = None;
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if cur.is_empty() && ch.is_ascii_digit() {
                continue;
            }
            cur.push(ch);
        } else if !cur.is_empty() {
            best = Some(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        best = Some(cur);
    }
    best
}

fn extract_identifiers(code: &str, language: Language) -> Vec<&str> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &code[start..i];
            if tok.len() >= 2 && !is_language_keyword(tok, language) {
                out.push(tok);
            }
        } else {
            i += 1;
        }
    }
    out
}

fn extract_query_terms(query: &str) -> HashSet<String> {
    let mut terms = HashSet::new();
    let mut cur = String::new();
    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            if cur.len() >= 2 {
                terms.insert(cur.to_ascii_lowercase());
            }
            cur.clear();
        }
    }
    if cur.len() >= 2 {
        terms.insert(cur.to_ascii_lowercase());
    }
    terms
}

fn matches_focus_terms(ident: &str, focus_terms: &HashSet<String>) -> bool {
    if focus_terms.is_empty() {
        return false;
    }
    let lower = ident.to_ascii_lowercase();
    focus_terms.contains(&lower)
}

fn is_control_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "if" | "else"
            | "for"
            | "while"
            | "switch"
            | "match"
            | "return"
            | "catch"
            | "try"
            | "sizeof"
            | "typeof"
            | "new"
            | "delete"
    )
}

fn is_language_keyword(tok: &str, language: Language) -> bool {
    if matches!(
        tok,
        "if" | "else"
            | "for"
            | "while"
            | "return"
            | "true"
            | "false"
            | "null"
            | "self"
            | "this"
            | "super"
            | "break"
            | "continue"
            | "case"
            | "default"
            | "switch"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "import"
            | "export"
            | "from"
            | "as"
            | "in"
            | "let"
            | "var"
            | "const"
            | "static"
            | "public"
            | "private"
            | "protected"
            | "void"
            | "int"
            | "bool"
            | "string"
            | "class"
            | "struct"
            | "enum"
            | "interface"
            | "type"
            | "fn"
            | "pub"
            | "mod"
            | "use"
            | "impl"
            | "trait"
            | "where"
            | "async"
            | "await"
            | "match"
            | "mut"
            | "ref"
            | "move"
            | "crate"
            | "def"
            | "None"
            | "True"
            | "False"
            | "pass"
            | "with"
            | "lambda"
            | "func"
            | "package"
            | "defer"
            | "chan"
            | "range"
    ) {
        return true;
    }

    if language == Language::Sql {
        let u = tok.to_ascii_uppercase();
        return matches!(
            u.as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "CREATE"
                | "TABLE"
                | "VIEW"
                | "INDEX"
                | "INSERT"
                | "INTO"
                | "UPDATE"
                | "DELETE"
                | "VALUES"
                | "PRIMARY"
                | "KEY"
                | "FOREIGN"
                | "REFERENCES"
                | "NOT"
                | "NULL"
                | "AND"
                | "OR"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "ON"
                | "TEXT"
                | "INTEGER"
                | "BIGINT"
                | "BOOLEAN"
                | "TIMESTAMP"
                | "VARCHAR"
                | "EXISTS"
                | "IF"
        );
    }

    false
}

/// Lightweight glob matcher supporting `*`, `**`, and `?` over normalized forward-slash paths.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_dp(&p, &t)
}

fn glob_match_dp(p: &[char], t: &[char]) -> bool {
    let m = p.len();
    let n = t.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;

    for i in (0..m).rev() {
        let is_double_star = p[i] == '*' && i + 1 < m && p[i + 1] == '*';
        for j in (0..=n).rev() {
            dp[i][j] = if is_double_star {
                // `**/` can match zero directory segments only at a path segment boundary.
                let at_segment_boundary = j == 0 || t[j - 1] == '/';
                let skip_dir = at_segment_boundary && i + 2 < m && p[i + 2] == '/' && dp[i + 3][j];
                let skip_stars = dp[i + 2][j];
                let consume_any = j < n && dp[i][j + 1];
                skip_dir || skip_stars || consume_any
            } else if p[i] == '*' {
                let skip = dp[i + 1][j];
                let consume_non_slash = j < n && t[j] != '/' && dp[i][j + 1];
                skip || consume_non_slash
            } else if p[i] == '?' {
                j < n && t[j] != '/' && dp[i + 1][j + 1]
            } else {
                j < n && p[i] == t[j] && dp[i + 1][j + 1]
            };
        }
    }

    dp[0][0]
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRepo {
        path: PathBuf,
    }

    impl TempRepo {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "yq_repomap_{tag}_{}_{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn write(&self, rel: &str, content: &str) {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn aider_edge_multiplier_matches_exact_specification() {
        assert!((aider_edge_multiplier("foo", 1, false, false) - 1.0).abs() < 1e-9);
        // Focus term: x10
        assert!((aider_edge_multiplier("foo", 1, true, false) - 10.0).abs() < 1e-9);
        // camelCase or snake_case len >= 8: x10
        assert!((aider_edge_multiplier("PaymentEngine", 1, false, false) - 10.0).abs() < 1e-9);
        assert!((aider_edge_multiplier("process_tx", 1, false, false) - 10.0).abs() < 1e-9);
        // Private (_prefix) or boilerplate (> 5 files): x0.1
        assert!((aider_edge_multiplier("_internal_state", 1, false, false) - 0.1).abs() < 1e-9);
        assert!((aider_edge_multiplier("helper", 6, false, false) - 0.1).abs() < 1e-9);
        // Active working set referencing file: x50
        assert!((aider_edge_multiplier("foo", 1, false, true) - 50.0).abs() < 1e-9);
        // Combined: focus term (10) * descriptive (10) * active working set (50) = 5000
        assert!((aider_edge_multiplier("reconcile_ledger", 1, true, true) - 5_000.0).abs() < 1e-9);
    }

    #[test]
    fn multi_language_scanner_extracts_exact_lines_and_kinds() {
        let repo = TempRepo::new("multilang");
        repo.write(
            "src/app.rs",
            "// comment struct FakeStruct\npub struct LedgerEngine<'a> {\n    pub tag: &'a str,\n}\n\nimpl<'a> LedgerEngine<'a> {\n    pub fn reconcile_batch(&self) -> bool { true }\n}\n",
        );
        repo.write(
            "web/client.ts",
            "export interface SessionToken {\n  id: string;\n}\nexport class AuthClient {\n  async refreshSession(tok: SessionToken) { return tok; }\n}\n",
        );
        repo.write(
            "ml/ranker.py",
            "\"\"\"class FakeDocstring:\n    pass\n\"\"\"\nclass ScoreRanker:\n    def compute_ppr(self, graph):\n        return graph\n",
        );
        repo.write(
            "svc/worker.go",
            "package svc\ntype JobQueue struct{}\nfunc (q *JobQueue) DispatchBatch() {}\n",
        );
        repo.write(
            "native/core.cpp",
            "namespace kv {\nstruct RingBuffer {\n    int size;\n};\nint flush_ring_buffer(RingBuffer* rb) {\n    return rb->size;\n}\n}\n",
        );
        repo.write(
            "jvm/Broker.java",
            "public class MessageBroker {\n    public void publishEvent(String topic) {\n    }\n}\n",
        );
        repo.write(
            "db/schema.sql",
            "-- CREATE TABLE ignored_comment\nCREATE TABLE IF NOT EXISTS ledger_entries (\n    id BIGINT PRIMARY KEY\n);\nCREATE UNIQUE INDEX idx_ledger_id ON ledger_entries(id);\n",
        );

        let index = RepoIndex::build(&repo.path).unwrap();
        assert_eq!(index.file_count(), 7);

        let rust_lookup = index.find_symbol("LedgerEngine", 10);
        assert!(
            rust_lookup
                .definitions
                .iter()
                .any(|d| d.kind == SymbolKind::Struct && d.line == 2)
        );
        assert!(index.find_symbol("FakeStruct", 10).definitions.is_empty());

        let ts_lookup = index.find_symbol("AuthClient", 10);
        assert_eq!(ts_lookup.definitions.len(), 1);
        assert_eq!(ts_lookup.definitions[0].line, 4);

        let py_lookup = index.find_symbol("compute_ppr", 10);
        assert_eq!(py_lookup.definitions.len(), 1);
        assert_eq!(py_lookup.definitions[0].kind, SymbolKind::Method);
        assert_eq!(py_lookup.definitions[0].line, 5);
        assert!(
            index
                .find_symbol("FakeDocstring", 10)
                .definitions
                .is_empty()
        );

        let go_lookup = index.find_symbol("DispatchBatch", 10);
        assert_eq!(go_lookup.definitions.len(), 1);
        assert_eq!(go_lookup.definitions[0].kind, SymbolKind::Method);

        let cpp_lookup = index.find_symbol("flush_ring_buffer", 10);
        assert_eq!(cpp_lookup.definitions.len(), 1);

        let java_lookup = index.find_symbol("publishEvent", 10);
        assert_eq!(java_lookup.definitions.len(), 1);

        let sql_lookup = index.find_symbol("ledger_entries", 10);
        assert_eq!(sql_lookup.definitions.len(), 1);
        assert_eq!(sql_lookup.definitions[0].kind, SymbolKind::Table);
        assert_eq!(sql_lookup.definitions[0].line, 2);
        assert!(
            index
                .find_symbol("ignored_comment", 10)
                .definitions
                .is_empty()
        );
    }

    #[test]
    fn ppr_ranks_focal_dependency_above_boilerplate_and_respects_token_budget() {
        let repo = TempRepo::new("ppr_rust");
        repo.write(".gitignore", "ignored_dir/\n*.generated.rs\n");
        repo.write("ignored_dir/skip.rs", "pub fn should_never_appear() {}\n");
        repo.write("src/gen.generated.rs", "pub fn generated_skip() {}\n");
        repo.write("target/debug/junk.rs", "pub fn target_skip() {}\n");
        // Binary file with .rs extension should be skipped cleanly.
        fs::create_dir_all(repo.path.join("src")).unwrap();
        fs::write(
            repo.path.join("src/binary_blob.rs"),
            b"\0\x01\x02pub fn bin() {}",
        )
        .unwrap();

        // Active working set file calls focal billing engine + generic helper.
        repo.write(
            "src/checkout_handler.rs",
            r#"
use crate::billing_engine::{SettlementLedger, execute_atomic_settlement};
use crate::boiler_1::helper;

pub fn handle_checkout_request() {
    let ledger = SettlementLedger::open();
    execute_atomic_settlement(&ledger);
    helper();
}
"#,
        );

        // Focal dependency file.
        repo.write(
            "src/billing_engine.rs",
            r#"
pub struct SettlementLedger {
    pub balance: i64,
}

impl SettlementLedger {
    pub fn open() -> Self {
        Self { balance: 0 }
    }
}

pub fn execute_atomic_settlement(ledger: &SettlementLedger) -> i64 {
    _private_scratch_pad(ledger.balance)
}

fn _private_scratch_pad(v: i64) -> i64 {
    v
}
"#,
        );

        // 7 boilerplate files all defining `helper` (> 5 definers => 0.1x boilerplate penalty).
        for i in 1..=7 {
            repo.write(
                &format!("src/boiler_{i}.rs"),
                &format!(
                    "pub fn helper() {{}}\npub fn _internal_noise_{i}() {{}}\npub struct BoilerNode{i};\n"
                ),
            );
        }

        let index = RepoIndex::build(&repo.path).unwrap();
        // Ignored / target / binary files must not be indexed.
        assert!(
            index
                .find_symbol("should_never_appear", 5)
                .definitions
                .is_empty()
        );
        assert!(
            index
                .find_symbol("generated_skip", 5)
                .definitions
                .is_empty()
        );
        assert!(index.find_symbol("target_skip", 5).definitions.is_empty());

        let map = index.build_map(&RepoMapRequest {
            focus_files: vec!["src/checkout_handler.rs".to_string()],
            query: Some(
                "Fix race condition in execute_atomic_settlement and SettlementLedger".into(),
            ),
            token_budget: 140,
            exclude_focus_files: false,
        });

        assert!(
            map.estimated_tokens <= 140,
            "packed tokens {} exceeded budget 140",
            map.estimated_tokens
        );
        assert!(map.rendered.contains('⋮'));
        assert!(map.rendered.contains("src/billing_engine.rs:"));
        assert!(map.rendered.contains("execute_atomic_settlement"));
        assert!(map.rendered.contains("SettlementLedger"));

        // Verify focal dependency symbols strictly outrank boilerplate `helper` and private `_private_scratch_pad`.
        let pos_settlement = map
            .ranked_definitions
            .iter()
            .position(|d| d.def.name == "execute_atomic_settlement")
            .unwrap();
        let pos_ledger = map
            .ranked_definitions
            .iter()
            .position(|d| d.def.name == "SettlementLedger" && d.def.kind == SymbolKind::Struct)
            .unwrap();
        let pos_helper = map
            .ranked_definitions
            .iter()
            .position(|d| d.def.name == "helper")
            .unwrap();
        let pos_private = map
            .ranked_definitions
            .iter()
            .position(|d| d.def.name == "_private_scratch_pad")
            .unwrap();

        assert!(pos_settlement < pos_helper);
        assert!(pos_ledger < pos_helper);
        assert!(pos_settlement < pos_private);

        // Verify cross-file symbol lookup finds definition and reference with exact line numbers.
        let sym = index.find_symbol("execute_atomic_settlement", 20);
        assert_eq!(sym.definitions.len(), 1);
        assert_eq!(sym.definitions[0].file, "src/billing_engine.rs");
        assert!(
            sym.references
                .iter()
                .any(|r| r.file == "src/checkout_handler.rs"
                    && r.snippet.contains("execute_atomic_settlement"))
        );
    }

    #[tokio::test]
    async fn repo_map_tool_supports_map_symbol_and_outline_actions() {
        let repo = TempRepo::new("tool");
        repo.write(
            "src/lib.rs",
            "pub struct AlphaRouter;\npub fn route_packet(r: &AlphaRouter) -> usize { 1 }\n",
        );
        repo.write(
            "src/main.rs",
            "fn main() { let r = AlphaRouter; route_packet(&r); }\n",
        );

        let boundary = WorkspaceBoundary::open(&repo.path).unwrap();
        let tool = RepoMapTool::with_boundary(Some(boundary));
        assert_eq!(tool.name(), "repo_map");

        let map_out = tool
            .execute(serde_json::json!({
                "action": "map",
                "path": ".",
                "focus_files": ["src/main.rs"],
                "query": "AlphaRouter",
                "token_budget": 512
            }))
            .await
            .unwrap();
        assert!(map_out.contains("AlphaRouter"));
        assert!(map_out.contains("src/lib.rs:"));

        let sym_out = tool
            .execute(serde_json::json!({
                "action": "symbol",
                "path": ".",
                "query": "route_packet"
            }))
            .await
            .unwrap();
        assert!(sym_out.contains("src/lib.rs:L2"));
        assert!(sym_out.contains("src/main.rs:L1"));

        let outline_out = tool
            .execute(serde_json::json!({
                "action": "outline",
                "path": "src/lib.rs"
            }))
            .await
            .unwrap();
        assert!(outline_out.contains("L1: pub struct AlphaRouter"));
        assert!(outline_out.contains("L2: pub fn route_packet"));

        // Path escape blocked by WorkspaceBoundary.
        let escape_err = tool
            .execute(serde_json::json!({
                "action": "outline",
                "path": "../../etc/passwd"
            }))
            .await;
        assert!(escape_err.is_err());
    }

    #[test]
    fn extract_go_def_handles_leading_unicode_and_multiple_spaces() {
        let repo = TempRepo::new("go_type_spaces");
        repo.write(
            "svc/types.go",
            "package svc\ntype \u{3000}a struct{}\ntype  Foo struct{}\ntype   Bar interface{}\n",
        );

        let index = RepoIndex::build(&repo.path).unwrap();

        let unicode_def = index.find_symbol("a", 10);
        assert_eq!(unicode_def.definitions.len(), 1);
        assert_eq!(unicode_def.definitions[0].kind, SymbolKind::Struct);
        assert_eq!(unicode_def.definitions[0].line, 2);

        let multi_space_struct = index.find_symbol("Foo", 10);
        assert_eq!(multi_space_struct.definitions.len(), 1);
        assert_eq!(multi_space_struct.definitions[0].kind, SymbolKind::Struct);
        assert_eq!(multi_space_struct.definitions[0].line, 3);

        let multi_space_iface = index.find_symbol("Bar", 10);
        assert_eq!(multi_space_iface.definitions.len(), 1);
        assert_eq!(multi_space_iface.definitions[0].kind, SymbolKind::Interface);
        assert_eq!(multi_space_iface.definitions[0].line, 4);
    }
}
