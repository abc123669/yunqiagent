// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-core —— yunqiagent 核心
//!
//! 模块：
//!   · `message`  对话消息模型
//!   · `error`    统一错误类型
//!   · `persona`  persona 设定（固定区，保序）
//!   · `tools`    五工具（固定顺序）+ 注册表
//!   · `prompt`   KV-cache 前缀组装（一等设计约束）
//!   · `text`     文本工具（按字符截断，错误/日志路径共用）

pub mod apply_patch;
pub mod compaction;
pub mod deep_research;
pub mod durable;
pub mod error;
pub mod file_state;
pub mod harness;
pub mod message;
pub mod net;
pub mod ops;
pub mod persona;
pub mod plan_dag;
pub mod playbook;
pub mod proc;
pub mod process_manager;
pub mod project_context;
pub mod prompt;
pub mod repo_map;
pub mod spill;
pub mod subagent;
pub mod text;
pub mod tools;
pub mod verifier;

pub use apply_patch::{
    APPLY_PATCH_DESCRIPTION, APPLY_PATCH_INPUT_SCHEMA, ApplyPatchReport, ApplyPatchTool,
    MatchPolicy, MatchTier, PatchBakeoffReport, PatchError, apply_patch_in_workspace, parse_patch,
    run_patch_bakeoff_benchmark,
};
pub use deep_research::{
    ArchivedSource, CitationRecord, CitationsManifest, ClaimEvidenceGraph, ConflictDisclosure,
    DEEP_RESEARCH_INPUT_SCHEMA, DeepResearchEngine, DeepResearchError, DeepResearchRunOutput,
    DeepResearchTool, EvidenceEdge, EvidenceRelation, EvidenceTargetType, ExtractedPage,
    FetchOutcome, FetchTarget, FetchedSourcePage, HttpResponse, HttpSearchBackend,
    HttpSourceFetcher, HttpTransport, InMemorySearchBackend, InMemorySourceFetcher,
    PlainHttp1Transport, QuoteVerificationFailure, RenderedResearchReport, ResearchBudget,
    ResearchClaim, ResearchEffort, ResearchFacet, ResearchPlan, ResearchRubricScore, SearchBackend,
    SearchResult, SourceArchive, SourceFetcher, SourceTier, StaleSourceFinding,
    UNVERIFIED_STATUS_TAG, UnverifiedFacet, UrlPolicy, VerificationReport,
    build_grounded_claim_graph, decompose_research_plan, extract_clean_markdown,
    fetch_sources_parallel, render_research_report, validate_research_url, verify_claim_graph,
};
pub use durable::{
    DurableError, DurableMissionStore, GuardrailDecision, GuardrailViolation, HitlKind, HitlTicket,
    HitlTicketStatus, InflightToolCall, MissionBudget, MissionCheckpoint, MissionEvent,
    MissionEventKind, MissionLease, MissionState, MissionStatus, RecoveryAction, RecoveryPlan,
    check_guardrails,
};
pub use error::{
    CORRELATION_ID_ENV, CORRELATION_ID_HEADER, ClassifyError, CoreError, CorrelationId,
    ErrorCategory, ErrorReceipt, ErrorSeverity, Recovery, ToolError, classify_error_text,
    classify_io_error, current_correlation_id, current_or_new_correlation_id, with_correlation_id,
};
pub use file_state::{
    FileSnapshot, FileStateCache, atomic_write_bytes, compact_unified_diff, detect_crlf,
    normalize_line_endings,
};
pub use harness::{
    ExecutionTrajectory, HarnessConfig, HarnessIntervention, MetacognitiveHarness, RecoveryArc,
    detect_test_weakening, infer_task_domain, is_verification_command, normalize_error_signature,
};
pub use message::{Message, Role, ToolCall, ToolResult};
pub use ops::{BackupConfig, BackupQueue, DangerOp, OpType};
pub use persona::{
    PERSONA_SCHEMA, Persona, PersonaAuditEntry, PersonaError, PersonaPatch, PersonaStore,
    PersonaTool,
};
pub use plan_dag::{NodeStatus, PlanDag, PlanDagError, PlanNode};
pub use playbook::{
    BulletCategory, BulletStatus, CurationReport, ExecutionAndAceBenchmarkReport, PlaybookBullet,
    PlaybookDelta, ProceduralPlaybook, reflect_trajectory, run_execution_and_ace_benchmark,
};
pub use process_manager::{
    DEFAULT_COMMAND_TIMEOUT_SECS, DEFAULT_HEAD_BYTES, DEFAULT_SPILL_MAX_BYTES, DEFAULT_TAIL_BYTES,
    HeadTailBuffer, JobId, JobPollResult, JobStatus, JobSummary, MAX_COMMAND_TIMEOUT_SECS,
    ProcessError, ProcessManager, ProcessManagerConfig, ShellKind, StartJobOutcome,
    StartJobRequest, find_in_path, resolve_shell,
};
pub use project_context::{
    DEFAULT_PROJECT_CONTEXT_MAX_BYTES, INSTRUCTION_FILENAMES, InstructionFile, LoadedSkill,
    ProjectContextBundle, ProjectContextConfig, ProjectContextError, ScopedRule, SkillCatalog,
    SkillMetadata, TruncatedFileInfo, find_project_root, load_project_context,
};
pub use prompt::{
    ACTOR_RULES, BuiltContext, ContextBuilder, STATIC_RULES, SYSTEM_PROMPT, StaticPrefix,
    brevity_hint, current_scene_hint, current_time_notice, distance_hint, frustration_hint,
    scene_hint, time_notice,
};
pub use repo_map::{
    DEFAULT_REPO_MAP_TOKEN_BUDGET, FileRank, Language, MAX_REPO_MAP_TOKEN_BUDGET,
    MIN_REPO_MAP_TOKEN_BUDGET, REPO_MAP_DESCRIPTION, REPO_MAP_INPUT_SCHEMA, REPO_MAP_TOOL_NAME,
    RankedDefinition, RepoIndex, RepoMapOutput, RepoMapRequest, RepoMapTool, SymbolDef, SymbolKind,
    SymbolLookupResult, SymbolRefHit, aider_edge_multiplier, build_repo_map, find_symbol,
    is_descriptive_identifier, outline_single_file,
};
pub use spill::{
    AntiThrashGuard, AntiThrashVerdict, BakeoffApproachMetrics, CacheFreshness,
    ContextCompressionBakeoffReport, DEFAULT_CACHE_TTL_SECS, DEFAULT_HANDOFF_MAX_CHARS,
    DEFAULT_PREVIEW_BUDGET_CHARS, DEFAULT_SOFT_INLINE_CHARS, DEFAULT_SOFT_INLINE_LINES,
    HANDOFF_HEADER_PREFIX, MICRO_COMPACT_MARKER, MicroCompactAction, MicroCompactConfig,
    MicroCompactPlanner, MicroCompactReport, SpillConfig, SpillReceipt, StructuredHandoff,
    ToolOutputSpillStore, apply_micro_compact, is_high_signal_error_line,
    run_context_compression_bakeoff,
};
pub use subagent::{
    GitWorktreeGuard, MAX_PARALLEL_SUBAGENTS, MAX_SUBAGENT_ITERATIONS, MAX_SUBAGENT_TIMEOUT_SECS,
    SUBAGENT_TOOL_DESCRIPTION, SUBAGENT_TOOL_INPUT_SCHEMA, SUBAGENT_TOOL_NAME, SubagentAction,
    SubagentConfig, SubagentExecutorFn, SubagentReport, SubagentRole, SubagentSpec, SubagentTool,
    WorktreeError,
};
pub use text::{truncate, truncate_ellipsis, truncate_with_marker};
pub use tools::concurrency::{
    ConcurrencyMode, ToolBatch, classify_tool_concurrency, is_provably_readonly_shell_cmd,
    partition_tool_calls,
};
pub use tools::plan::{
    MAX_PLAN_NODES, PLAN_TOOL_DESCRIPTION, PLAN_TOOL_INPUT_SCHEMA, PLAN_TOOL_NAME,
    PlanProgressStats, PlanTool, compute_progress_stats,
};
pub use tools::{
    Tool, ToolDefinition, ToolRegistry, WorkspaceBoundary, confine_path, unattended_workspace,
};
pub use verifier::{
    AsyncVerificationHook, CandidateCheckResult, CandidateEvaluation, CommandVerificationHook,
    DEFAULT_MAX_COMPACT_DIAGNOSTICS, DEFAULT_VERIFY_TIMEOUT_SECS, DiagnosticSeverity,
    FnVerificationHook, MAX_TOURNAMENT_CANDIDATES, MAX_VERIFY_TIMEOUT_SECS, PatchCandidate,
    PatchTournament, ProjectToolchain, StructuredDiagnostic, ToolchainKind, TournamentReport,
    VERIFY_TOOL_DESCRIPTION, VERIFY_TOOL_INPUT_SCHEMA, VERIFY_TOOL_NAME, VerificationHook,
    VerifierError, VerifyFuture, VerifyTool, audit_patch_for_reward_hacking,
    detect_project_toolchain, parse_diagnostics, render_compact_diagnostics,
    render_compact_diagnostics_with_limit,
};
