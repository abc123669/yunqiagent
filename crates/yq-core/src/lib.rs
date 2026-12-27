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

pub mod compaction;
pub mod error;
pub mod harness;
pub mod message;
pub mod net;
pub mod ops;
pub mod persona;
pub mod plan_dag;
pub mod playbook;
mod proc;
pub mod prompt;
pub mod text;
pub mod tools;

pub use error::{
    CORRELATION_ID_ENV, CORRELATION_ID_HEADER, ClassifyError, CoreError, CorrelationId,
    ErrorCategory, ErrorReceipt, ErrorSeverity, Recovery, ToolError, classify_error_text,
    classify_io_error, current_correlation_id, current_or_new_correlation_id, with_correlation_id,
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
pub use prompt::{
    ACTOR_RULES, BuiltContext, ContextBuilder, STATIC_RULES, SYSTEM_PROMPT, StaticPrefix,
    brevity_hint, current_scene_hint, current_time_notice, distance_hint, frustration_hint,
    scene_hint, time_notice,
};
pub use text::{truncate, truncate_ellipsis, truncate_with_marker};
pub use tools::{
    Tool, ToolDefinition, ToolRegistry, WorkspaceBoundary, confine_path, unattended_workspace,
};
