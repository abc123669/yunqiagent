// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Hub 智能路由（P2 第一期：规则优先层，纯函数为主，全部可单测）。
//!
//! 设计纪律：
//!   · **纯函数**：[`route`] 不做任何 IO。执行器在线性、活跃并发、历史成绩
//!     都由调用方（[`crate::manager`]）从 `hub_executors` / `hub_executions`
//!     / `hub_tasks` 读出后以快照传入，便于无库单测，也让路由决策可复现；
//!   · **不伪造统计**：查不到历史（`outcomes = None`）或样本不足时，成功率
//!     **不参与评分**，并在理由里写明——绝不臆造分数；
//!   · **规则表是保守启发式**：关键词 → 能力位需求 的映射只依据
//!     `crate::registry::static_capabilities` 已核实的静态能力表字段，
//!     不代表 LLM 真实能力（见 [`capability_requirements`] 注释）；
//!   · **第二期接口预留**：[`RouteClassifier`]，默认实现 [`NoopClassifier`]
//!     （恒返回 None = 纯规则层）。LLM 分类器实现该 trait 后经
//!     `Manager::with_classifier` 插入，不改 [`route`] 签名。
//!
//! 硬过滤（排除，附中文原因，见 [`hard_rejection`]）：
//!   1. workspace 不受信 / 不存在（[`WorkspaceStatus`]，沿用 worker 侧
//!      「配置目录必须存在」的校验语义）；
//!   2. 禁用执行器（`hub_executors.enabled = false`）；未被 scan 探测到的行
//!      根本不存在，等价「离线」；
//!   3. 无专用适配器（`manager::adapter_for` 只认 codex-cli / opencode / deepseek-harness / antigravity，
//!      其余会被**名不副实**地排除，见 [`adapter_supported`]）；
//!   4. 并发已满（活跃 execution 数 ≥ 上限；上限取策略常量，因为
//!      `hub_executors` **没有并发列**，见 [`RoutePolicy::concurrency_cli`]）。
//!
//! 软评分（越大越优先，逐项写进中文理由）：能力匹配 → 实现成熟度亲和 →
//! 空闲优先 → 最近成功率（有历史才用）→ 同类任务粘性；
//! 同分按执行器名升序，保证排序**确定性**（UI 可复现同一决策）。
//!
//! 无任何可用执行器 → [`RouteOutcome::NoExecutorAvailable`]：逐候选给出被排除
//! 的中文原因，由 manager 落成任务事件 + 终态，**绝不静默排队**。

use serde_json::{Value, json};

// ═══════════════════════════════════════════════════════════════
// 任务类别：关键词启发式 + 第二期分类器接口
// ═══════════════════════════════════════════════════════════════

/// 规则层认识的任务类别。第二期 LLM 分类器若返回未知标签，按
/// [`TaskKind::Generic`] 处理（不臆造能力需求，但仍参与同类粘性匹配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// 通用编码/实现类。
    Code,
    /// 测试类（单测、用例、回归）。
    Test,
    /// 缺陷修复/调试类。
    Debug,
    /// 重构类。
    Refactor,
    /// 文档/说明类。
    Docs,
    /// 无法判定。
    Generic,
}

impl TaskKind {
    /// 稳定标签（进事件流 / 粘性匹配键）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Test => "test",
            Self::Debug => "debug",
            Self::Refactor => "refactor",
            Self::Docs => "docs",
            Self::Generic => "generic",
        }
    }

    /// 由标签字符串还原（未知 → None，调用方落 Generic 但保留原标签做粘性）。
    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "code" | "coding" | "implementation" => Some(Self::Code),
            "test" | "tests" | "testing" | "unit_test" => Some(Self::Test),
            "debug" | "fix" | "bugfix" | "bug" => Some(Self::Debug),
            "refactor" | "refactoring" => Some(Self::Refactor),
            "docs" | "doc" | "documentation" => Some(Self::Docs),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    /// 中文可读名（进事件流给 UI 展示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Code => "编码实现",
            Self::Test => "测试",
            Self::Debug => "调试修复",
            Self::Refactor => "重构",
            Self::Docs => "文档",
            Self::Generic => "未分类",
        }
    }
}

/// 关键词表（**保守启发式，不是能力声明**）。命中顺序即优先级：
/// refactor → debug → test → docs → code → generic。
/// 只放「任务文本里高频出现、误判代价低」的词；宁可不分类
/// （Generic = 不附加能力需求）也不要过度分类。
const KEYWORDS: &[(TaskKind, &[&str])] = &[
    (
        TaskKind::Refactor,
        &[
            "重构",
            "抽取",
            "解耦",
            "refactor",
            "restructure",
            "rename",
            "重命名",
        ],
    ),
    (
        TaskKind::Debug,
        &[
            "修复",
            "报错",
            "调试",
            "崩溃",
            "不工作",
            "bug",
            "fix",
            "debug",
            "crash",
            "regression",
            "stack trace",
            "panic",
        ],
    ),
    (
        TaskKind::Test,
        &[
            "测试",
            "单测",
            "用例",
            "覆盖率",
            "test",
            "tests",
            "spec",
            "coverage",
        ],
    ),
    (
        TaskKind::Docs,
        &[
            "文档",
            "说明",
            "注释",
            "readme",
            "doc",
            "documentation",
            "changelog",
            "翻译",
        ],
    ),
    (
        TaskKind::Code,
        &[
            "实现",
            "开发",
            "写代码",
            "编码",
            "功能",
            "接口",
            "编译",
            "构建",
            "函数",
            "模块",
            "服务",
            "code",
            "implement",
            "feature",
            "build",
            "api",
            "rust",
            "python",
            "javascript",
            "typescript",
        ],
    ),
];

/// 关键词 → 类别（纯函数，ASCII 部分大小写不敏感；中英文均可）。
/// 出处：任务书「规则优先，第一期不接 LLM 分类器」。判不出来返回
/// [`TaskKind::Generic`]，此时不附加任何能力需求（不臆造）。
pub fn detect_task_kind(goal: &str) -> TaskKind {
    let text = goal.to_lowercase();
    for (kind, words) in KEYWORDS {
        if words.iter().any(|word| text.contains(word)) {
            return *kind;
        }
    }
    TaskKind::Generic
}

/// 类别 → 能力位需求（读 `hub_executors.capabilities` 的 JSON 字段名）。
///
/// 保守性说明：需求项只取 `crate::registry::static_capabilities` 已附官方
/// 来源核实的字段（如「编码类需要 worktree 隔离」源自 codex `exec --worktree`
/// 的官方能力，registry 注释给出 URL），**不是对模型智商的判断**。未知
/// 执行器能力全 false → 自然拿不到这部分分（诚实，不伪造）。
pub fn capability_requirements(kind: TaskKind) -> &'static [&'static str] {
    match kind {
        TaskKind::Code | TaskKind::Refactor => {
            &["non_interactive", "structured_output", "worktree_isolation"]
        }
        TaskKind::Test => &["non_interactive", "structured_output"],
        TaskKind::Debug => &["non_interactive", "structured_output", "session_resume"],
        TaskKind::Docs => &["non_interactive"],
        TaskKind::Generic => &[],
    }
}

/// 分类器接口（第二期 LLM 分类器走这里插入，签名已冻结）。
///
/// 约定：返回 `Some(label)` 覆盖关键词启发式；label 建议取 [`TaskKind::as_str`]
/// 取值域，未知标签按 Generic 处理但**仍以原标签参与粘性匹配**。实现必须无
/// 副作用、可并发调用；耗时/失败由调用方（manager）兜底——[`route`] 本身仍是
/// 纯函数，分类器以参数注入。
pub trait RouteClassifier: Send + Sync {
    /// 任务文本 → 类别标签（None = 不表态，退回规则层关键词启发式）。
    fn classify(&self, goal: &str) -> Option<String>;

    /// 来源名（进事件流，便于 UI 区分规则层 / LLM 层）。
    fn name(&self) -> &str {
        "route-classifier"
    }
}

/// 第一期默认实现：永不表态（纯规则层）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopClassifier;

impl RouteClassifier for NoopClassifier {
    fn classify(&self, _goal: &str) -> Option<String> {
        None
    }

    fn name(&self) -> &str {
        "noop"
    }
}

// ═══════════════════════════════════════════════════════════════
// 输入快照（由 manager 读库构造，route 保持纯函数）
// ═══════════════════════════════════════════════════════════════

/// workspace 校验结论（调用方算好传入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceStatus {
    /// 目录存在且可用。
    Ok,
    /// 目录不存在 / 不是目录（沿用 worker `config.rs`「workspace does not
    /// exist」的校验语义）。
    Missing(String),
    /// 存在但不受信（第二期接 workspace 信任表；第一期调用方可不产生）。
    Untrusted(String),
}

impl WorkspaceStatus {
    /// 中文排除原因（None = 可用）。
    pub fn rejection(&self) -> Option<String> {
        match self {
            Self::Ok => None,
            Self::Missing(detail) => Some(format!("工作目录不受信或不存在：{detail}")),
            Self::Untrusted(detail) => Some(format!("工作目录未获授权：{detail}")),
        }
    }

    /// 显式指定路径专用：只有「不受信」才阻断（安全边界不因偏好让路）；
    /// 「不存在/不可访问」降级为**告警理由**——沿用 P1 提交语义（目录问题由
    /// 执行器侧真实报错上报），避免在本机路径上改变既有行为。
    pub fn explicit_block(&self) -> Option<String> {
        match self {
            Self::Untrusted(detail) => Some(format!("工作目录未获授权：{detail}")),
            _ => None,
        }
    }

    /// 显式指定路径的告警理由（None = 无需提示）。
    pub fn explicit_warning(&self) -> Option<String> {
        self.rejection()
    }
}

/// 校验本机工作目录（真实 fs 检查，manager 调用；与 [`route`] 分离以便单测）。
///
/// 相对路径按 **Hub 进程当前目录**解析——与 codex adapter 的 `-C <workdir>`
/// 传参语义一致（子进程同在该 CWD 下起）。空串视为未指定。
pub fn workspace_status(workspace: &str) -> WorkspaceStatus {
    let trimmed = workspace.trim();
    if trimmed.is_empty() {
        return WorkspaceStatus::Missing("未指定工作目录".to_string());
    }
    match std::fs::metadata(trimmed) {
        Ok(meta) if meta.is_dir() => WorkspaceStatus::Ok,
        Ok(_) => WorkspaceStatus::Missing(format!("'{trimmed}' 不是目录")),
        Err(_) => WorkspaceStatus::Missing(format!("'{trimmed}' 不存在或不可访问")),
    }
}

/// 单个执行器近端历史成败（来源：`hub_executions.state ∈ {succeeded, failed}`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutcomeStats {
    pub succeeded: usize,
    pub failed: usize,
}

impl OutcomeStats {
    pub fn samples(&self) -> usize {
        self.succeeded + self.failed
    }
}

/// 粘性记录：近期某类别任务曾在哪个执行器上成功（来源：`hub_tasks` 联
/// `hub_executions` / 直接读 `hub_tasks.executor` 的 succeeded 行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickyRecord {
    pub category: String,
    pub executor: String,
}

/// 参与路由的候选执行器快照（一行候选）。
#[derive(Debug, Clone)]
pub struct ExecutorSnapshot {
    /// `hub_executors.name`。
    pub name: String,
    /// `hub_executors.kind`（"cli" / "http"）。
    pub kind: String,
    /// `hub_executors.enabled`；false = 禁用（硬排除）。未被 scan 探测到的
    /// 执行器不会出现在列表里，等价「离线」，由 manager 在理由中说明。
    pub enabled: bool,
    /// `hub_executors.capabilities` JSON（registry 静态能力表写入）。
    pub capabilities: Value,
    /// 该机当前活跃 execution 数（state ∈ {starting, running}）。
    pub active_runs: usize,
    /// 最近成败统计；`None` = 库里查不到历史 → 成功率**不参与评分**。
    pub outcomes: Option<OutcomeStats>,
}

/// 路由请求（任务视角输入）。
#[derive(Debug, Clone)]
pub struct RouteRequest<'a> {
    /// 任务目标文本（goal/prompt）。
    pub goal: &'a str,
    /// 工作目录（原样，供理由文案）。
    pub workspace: &'a str,
    /// workspace 校验结论（manager 用 [`workspace_status`] 算）。
    pub workspace_status: WorkspaceStatus,
    /// 显式指定执行器（非 auto 关键字时跳过评分直选）。
    pub explicit_executor: Option<&'a str>,
    /// 调用方已知的任务类别标签（优先级高于分类器与关键词；None 表示无）。
    pub category: Option<&'a str>,
    /// 超时偏好。**第一期不参与评分**：执行器耗时/排队统计尚未沉淀，
    /// 用它打分等于臆造。字段先占位，第二期接历史延迟后再启用。
    pub timeout_seconds: Option<u64>,
    /// 近期同类成功任务记录（manager 从库里按窗口取出，越新越前）。
    pub sticky: Vec<StickyRecord>,
}

impl<'a> RouteRequest<'a> {
    /// 便捷构造（workspace 默认已校验通过，调用方按需覆盖）。
    pub fn new(goal: &'a str, workspace: &'a str) -> Self {
        Self {
            goal,
            workspace,
            workspace_status: WorkspaceStatus::Ok,
            explicit_executor: None,
            category: None,
            timeout_seconds: None,
            sticky: Vec::new(),
        }
    }

    pub fn workspace_status(mut self, status: WorkspaceStatus) -> Self {
        self.workspace_status = status;
        self
    }

    pub fn explicit_executor(mut self, executor: &'a str) -> Self {
        self.explicit_executor = Some(executor);
        self
    }

    pub fn category(mut self, category: &'a str) -> Self {
        self.category = Some(category);
        self
    }

    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout_seconds = Some(seconds);
        self
    }

    pub fn sticky(mut self, records: Vec<StickyRecord>) -> Self {
        self.sticky = records;
        self
    }
}

/// 判定提交里的 executor 字段是否要求「自动选择」。
///
/// 空串 / `auto` / `自动` 视为自动；其余按显式指定处理。第一期 CLI 仍传
/// 具体执行器名（不动 yq-cli），`hub submit --executor auto` 即走本路由。
pub fn is_auto_selection(executor: &str) -> bool {
    matches!(
        executor.trim().to_ascii_lowercase().as_str(),
        "" | "auto" | "自动" | "自动选择"
    )
}

/// 注册表为空（本机尚未 `scan_executors`）时自动选择的兜底执行器。
///
/// 诚实说明：这不是「猜它在线」，而是与既有 CLI 缺省
/// （`yq-cli::DELEGATE_EXECUTOR` = codex-cli）保持一致的回退值，
/// 理由字符串会明确标注「在线性未核验」。
pub const UNSCANNED_FALLBACK_EXECUTOR: &str = "codex-cli";

/// 只有配了专用适配器（`Manager::adapter_for`）的执行器才可被自动路由选中：
/// `opencode` → HTTP adapter，`codex-cli` → CLI adapter；`claude-code` /
/// `hermes` 目前没有本机 Hub 专用适配器，属于**名不副实**，第一期诚实排除
///（第二期补 adapter 后加入此表）。显式指定时 Manager 也会拒绝，不会 fallback。
pub const DEFAULT_SUPPORTED_EXECUTORS: &[&str] =
    &["codex-cli", "opencode", "deepseek-harness", "antigravity"];

pub fn adapter_supported(name: &str) -> bool {
    DEFAULT_SUPPORTED_EXECUTORS.contains(&name)
}

// ═══════════════════════════════════════════════════════════════
// 策略参数
// ═══════════════════════════════════════════════════════════════

/// 亲和规则备注（进理由字符串，避免读者把它当成能力伪造）。
const AFFINITY_NOTE: &str = "规则表：代码类任务优先本机直管参考实现（保守启发式，非模型能力断言）";

/// 路由策略（权重 + 并发上限 + 历史窗口 + 可派发执行器白名单）。默认值偏
/// 保守：能力匹配与真实历史成绩权重最高，其余为次要信号；全部可注入便于
/// 测试与调参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePolicy {
    /// CLI 型执行器并发上限。`hub_executors` **没有并发列**，故取策略常量：
    /// 本机一次只放一个 codex 子进程（最保守，避免相互抢 CPU/网络）。
    pub concurrency_cli: usize,
    /// HTTP 型（opencode serve）并发上限：常驻服务，`prompt_async` 按 session
    /// 独立 → 保守给 2（不是官方承诺值，可被配置覆盖）。
    pub concurrency_http: usize,
    /// 每个命中的能力位需求加分。
    pub weight_capability: i64,
    /// 代码类任务的「实现成熟度」亲和加分（出处见 [`AFFINITY_NOTE`]）。
    pub weight_affinity: i64,
    /// 完全空闲加分。
    pub weight_idle: i64,
    /// 有余量但非空闲加分。
    pub weight_spare: i64,
    /// 成功率满权加分（线性缩放到 `[0, weight_success_rate]`）。
    pub weight_success_rate: i64,
    /// 同类任务粘性加分。
    pub weight_sticky: i64,
    /// 成功率生效所需最少样本数；不足则不参与评分。
    pub min_history_samples: usize,
    /// 成功率统计窗口：最近 N 条 `hub_executions` 终态行。
    pub history_window: usize,
    /// 粘性窗口：只看最近 N 条记录。
    pub sticky_window: usize,
    /// 注册表为空（本机尚未 `scan_executors`）时，自动路由是否回退到
    /// [`UNSCANNED_FALLBACK_EXECUTOR`]。
    ///
    /// 默认 **false = 诚实报错**（无从核验在线性就不猜）；置 true 才沿用
    /// CLI 缺省口径直接派 codex-cli（理由仍标「在线性未核验」）。
    pub fallback_to_default_when_unscanned: bool,
    /// 可自动派发的执行器白名单（等价 [`adapter_supported`]，但可注入，
    /// 供第二期新 adapter 上线与单测合成名字使用；第二期补 claude-code /
    /// hermes 适配器后加入此表即可，不改路由函数）。
    pub supported_executors: Vec<String>,
}

impl Default for RoutePolicy {
    fn default() -> Self {
        Self {
            concurrency_cli: 1,
            concurrency_http: 2,
            weight_capability: 3,
            weight_affinity: 2,
            weight_idle: 4,
            weight_spare: 1,
            weight_success_rate: 8,
            weight_sticky: 3,
            min_history_samples: 3,
            history_window: 50,
            sticky_window: 20,
            fallback_to_default_when_unscanned: false,
            supported_executors: DEFAULT_SUPPORTED_EXECUTORS
                .iter()
                .map(|name| name.to_string())
                .collect(),
        }
    }
}

impl RoutePolicy {
    /// 按 kind（"cli"/"http"）取并发上限；未知 kind 取最保守的 1。
    pub fn concurrency_for(&self, kind: &str) -> usize {
        let limit = match kind.trim().to_ascii_lowercase().as_str() {
            "cli" => self.concurrency_cli,
            "http" => self.concurrency_http,
            _ => 1,
        };
        limit.max(1)
    }

    /// 白名单判定（空表 = 保守地谁都不许派发，绝不放开成「全都试一把」）。
    pub fn is_supported(&self, name: &str) -> bool {
        self.supported_executors.iter().any(|item| item == name)
    }

    /// 允许把某执行器加入可派发白名单（第二期新 adapter 上线用）。
    pub fn allow_executor(&mut self, name: &str) {
        if !self.is_supported(name) {
            self.supported_executors.push(name.to_string());
        }
    }

    /// 允许一组执行器（builder 风格）。
    pub fn with_supported(mut self, names: &[&str]) -> Self {
        for name in names {
            if !self.is_supported(name) {
                self.supported_executors.push((*name).to_string());
            }
        }
        self
    }
}

// ═══════════════════════════════════════════════════════════════
// 输出
// ═══════════════════════════════════════════════════════════════

/// 路由模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMode {
    /// 用户显式指定（跳过评分）。
    Explicit,
    /// 规则评分选择。
    Scored,
    /// 注册表为空时的兜底回退（在线性未核验）。
    FallbackUnscanned,
}

impl RouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Scored => "scored",
            Self::FallbackUnscanned => "fallback_unscanned",
        }
    }
}

/// 单个候选的评估结果（排序后放进 [`RoutePlan::ranked`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredCandidate {
    pub executor: String,
    pub score: i64,
    /// 中文理由（逐项评分来源 + 结论）。
    pub reasons: Vec<String>,
    /// 任务类别标签。
    pub category: String,
}

/// 被排除的候选及中文原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedCandidate {
    pub executor: String,
    pub reason: String,
}

/// 选中计划（含完整排序，供 UI/审计复现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub mode: RouteMode,
    pub selected: String,
    pub ranked: Vec<ScoredCandidate>,
    pub excluded: Vec<ExcludedCandidate>,
    /// 整体中文结论（一句）。
    pub summary: String,
}

/// 无可用执行器：逐个候选的排除原因（+ 无候选时的整体说明）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoExecutorAvailable {
    pub reasons: Vec<ExcludedCandidate>,
    /// 整体说明（候选列表为空 / workspace 被拒等）。
    pub notes: Vec<String>,
}

impl NoExecutorAvailable {
    /// 拼成一行中文文本（落 `hub_tasks.error`）。
    pub fn message(&self) -> String {
        let mut out = String::from("无可用执行器：");
        if self.reasons.is_empty() {
            if self.notes.is_empty() {
                out.push_str("没有候选执行器参与路由");
            } else {
                out.push_str(&self.notes.join("；"));
            }
        } else {
            let parts: Vec<String> = self
                .reasons
                .iter()
                .map(|item| format!("{} → {}", item.executor, item.reason))
                .collect();
            out.push_str(&parts.join("；"));
            if !self.notes.is_empty() {
                out.push_str(&format!("（{}）", self.notes.join("；")));
            }
        }
        out
    }

    /// 拒绝是否**只因为并发已满**（没有任何结构性原因）。
    ///
    /// 调用方（[`crate::manager`]）用它区分两种「没有执行器」：
    ///   · 结构性不可用（未探测到 / 已禁用 / 无专用适配器 / 目录不受信）→
    ///     如实落 `no_executor` 终态，重试也不会变；
    ///   · 瞬时容量不足（另一 Hub 刚把并发位领走）→ 任务应留在队列等空位，
    ///     不能永久失败。
    ///
    /// 「并发已满」的原因文本由 [`hard_rejection`] 统一用
    /// [`SATURATION_PREFIX`] 开头，别处不会拼出同前缀。`notes` 不参与判定：
    /// 全部候选被硬过滤时 [`route`] 会补一条「候选执行器 N 个全部被硬过滤
    /// 排除」的通用说明；结构性原因（目录不受信、注册表为空）本身就会出现在
    /// `reasons` 里或让 `reasons` 为空，不会与「全部并发已满」共存。
    pub fn capacity_only(&self) -> bool {
        !self.reasons.is_empty()
            && self
                .reasons
                .iter()
                .all(|item| item.reason.starts_with(SATURATION_PREFIX))
    }
}

/// 路由结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    Selected(RoutePlan),
    NoExecutorAvailable(NoExecutorAvailable),
}

impl RouteOutcome {
    /// 选中的执行器（None = 无可用）。
    pub fn selected(&self) -> Option<&str> {
        match self {
            Self::Selected(plan) => Some(plan.selected.as_str()),
            Self::NoExecutorAvailable(_) => None,
        }
    }

    /// 计划（None = 无可用）。
    pub fn plan(&self) -> Option<&RoutePlan> {
        match self {
            Self::Selected(plan) => Some(plan),
            Self::NoExecutorAvailable(_) => None,
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// 核心纯函数
// ═══════════════════════════════════════════════════════════════

/// 有效类别：调用方传入 > 分类器 > 关键词启发式。
/// 返回 `(类别, 标签)`：标签保留原始字符串（LLM 自定义标签也照原样参与粘性）。
pub fn effective_kind(
    request: &RouteRequest<'_>,
    classifier: &dyn RouteClassifier,
) -> (TaskKind, String) {
    let label = request
        .category
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| classifier.classify(request.goal))
        .unwrap_or_else(|| detect_task_kind(request.goal).as_str().to_string());
    let kind = TaskKind::from_label(&label).unwrap_or(TaskKind::Generic);
    (kind, label)
}

fn capability_hit(caps: &Value, key: &str) -> bool {
    caps.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// 「并发已满」排除原因的固定前缀。
///
/// [`NoExecutorAvailable::capacity_only`] 靠它把瞬时容量不足和结构性不可用
/// 分开；改文案时必须同步这里，避免判定失效。
pub const SATURATION_PREFIX: &str = "并发已满";

/// 硬过滤：返回排除原因（None = 通过）。顺序 = 理由顺序。
///
/// 离线语义：未被 `scan_executors` 探测到的执行器根本不在 `hub_executors`
/// 表里（即不出现在候选快照中）——由 manager 在理由中说明；表内 `enabled =
/// false` = 手动禁用，同样硬排除。
pub fn hard_rejection(candidate: &ExecutorSnapshot, policy: &RoutePolicy) -> Option<String> {
    if !candidate.enabled {
        return Some("已禁用（hub_executors.enabled=false）".to_string());
    }
    if !policy.is_supported(&candidate.name) {
        return Some(format!(
            "尚无专用适配器（adapter_for 仅支持 {:?}），拒绝名不副实地派发到 {:?} 进程",
            policy.supported_executors, candidate.name
        ));
    }
    let limit = policy.concurrency_for(&candidate.kind);
    if candidate.active_runs >= limit {
        return Some(format!(
            "{SATURATION_PREFIX}（活跃 {}/上限 {limit}）",
            candidate.active_runs
        ));
    }
    None
}

/// 规则路由主入口（**纯函数**：不读库、不起进程、不看时钟）。
pub fn route(
    request: &RouteRequest<'_>,
    candidates: &[ExecutorSnapshot],
    classifier: &dyn RouteClassifier,
    policy: &RoutePolicy,
) -> RouteOutcome {
    let (kind, category_label) = effective_kind(request, classifier);
    let workspace_reason = request.workspace_status.rejection();
    let explicit = request
        .explicit_executor
        .map(str::trim)
        .filter(|value| !value.is_empty() && !is_auto_selection(value))
        .map(|value| value.to_string());

    // ── 用户显式指定：尊重用户，跳过评分直选 ──
    if let Some(name) = &explicit {
        // 不受信目录即使在空注册表（无从核验）下也必须阻断。
        if let Some(reason) = request.workspace_status.explicit_block() {
            return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
                reasons: vec![ExcludedCandidate {
                    executor: name.clone(),
                    reason,
                }],
                notes: Vec::new(),
            });
        }
        // 注册表为空 = 本机未 scan，无从核验在线性 → 仍直选（与既有 CLI 行为一致）。
        if candidates.is_empty() {
            let mut reasons = vec![format!("用户显式指定执行器 {name}，跳过评分直选")];
            if let Some(warning) = request.workspace_status.explicit_warning() {
                reasons.push(format!("{warning}（显式指定不拦截，交由执行器侧报错）"));
            }
            return RouteOutcome::Selected(RoutePlan {
                mode: RouteMode::Explicit,
                selected: name.clone(),
                ranked: vec![ScoredCandidate {
                    executor: name.clone(),
                    score: 0,
                    reasons,
                    category: category_label.clone(),
                }],
                excluded: Vec::new(),
                summary: format!("用户显式指定：{name}（注册表为空，未核验在线性）"),
            });
        }
        let Some(candidate) = candidates.iter().find(|item| &item.name == name) else {
            let mut reason = "未探测到该执行器（离线：不在 hub_executors 注册表中）".to_string();
            if let Some(ws) = &workspace_reason {
                reason = format!("{ws}；{reason}");
            }
            return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
                reasons: vec![ExcludedCandidate {
                    executor: name.clone(),
                    reason,
                }],
                notes: vec![format!("用户显式指定的执行器不可用：{name}")],
            });
        };
        if let Some(reason) = hard_rejection(candidate, policy) {
            return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
                reasons: vec![ExcludedCandidate {
                    executor: candidate.name.clone(),
                    reason,
                }],
                notes: vec![format!("用户显式指定的执行器不可用：{}", candidate.name)],
            });
        }
        // 显式指定的 workspace 告警：「不受信」已在入口阻断；「不存在」
        // 降级为理由（保持 P1 提交语义：目录问题由执行器侧真实报错上报）。
        let mut reasons = vec![format!(
            "用户显式指定执行器 {}，跳过评分直选",
            candidate.name
        )];
        let limit = policy.concurrency_for(&candidate.kind);
        if candidate.active_runs > 0 {
            reasons.push(format!(
                "当前活跃 {}/上限 {limit}（显式指定优先于并发策略，仍直选）",
                candidate.active_runs
            ));
        }
        if let Some(warning) = request.workspace_status.explicit_warning() {
            reasons.push(format!("{warning}（显式指定不拦截，交由执行器侧报错）"));
        }
        return RouteOutcome::Selected(RoutePlan {
            mode: RouteMode::Explicit,
            selected: candidate.name.clone(),
            ranked: vec![ScoredCandidate {
                executor: candidate.name.clone(),
                score: 0,
                reasons,
                category: category_label.clone(),
            }],
            excluded: Vec::new(),
            summary: format!("用户显式指定：{}", candidate.name),
        });
    }

    // ── 自动路由：注册表为空 → 默认诚实报错；显式开启策略才回退 ──
    if candidates.is_empty() {
        if !policy.fallback_to_default_when_unscanned {
            let mut notes = vec![
                "执行器注册表为空（尚未 scan_executors，或 PATH 探测全部失败）".to_string(),
                "按『禁猜』纪律不自动回退：请先 `hub scan`，或显式指定 --executor".to_string(),
            ];
            if let Some(reason) = &workspace_reason {
                notes.insert(0, reason.clone());
            }
            return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
                reasons: Vec::new(),
                notes,
            });
        }
        if workspace_reason.is_some() {
            // workspace 都不合法，回退也没意义：如实报错。
            return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
                reasons: Vec::new(),
                notes: vec![
                    workspace_reason.clone().unwrap_or_default(),
                    "执行器注册表为空（尚未 scan_executors）".to_string(),
                ],
            });
        }
        let note = format!(
            "执行器注册表为空（尚未 scan_executors），按策略回退本机默认 {UNSCANNED_FALLBACK_EXECUTOR}，在线性未核验"
        );
        return RouteOutcome::Selected(RoutePlan {
            mode: RouteMode::FallbackUnscanned,
            selected: UNSCANNED_FALLBACK_EXECUTOR.to_string(),
            ranked: vec![ScoredCandidate {
                executor: UNSCANNED_FALLBACK_EXECUTOR.to_string(),
                score: 0,
                reasons: vec![note],
                category: category_label.clone(),
            }],
            excluded: Vec::new(),
            summary: format!(
                "注册表为空，回退默认执行器 {UNSCANNED_FALLBACK_EXECUTOR}（在线性未核验）"
            ),
        });
    }

    // ── 硬过滤 + 软评分 ──
    let requirements = capability_requirements(kind);
    let mut ranked: Vec<ScoredCandidate> = Vec::new();
    let mut excluded: Vec<ExcludedCandidate> = Vec::new();

    for candidate in candidates {
        // workspace 级排除对所有候选同因，先判。
        if let Some(reason) = &workspace_reason {
            excluded.push(ExcludedCandidate {
                executor: candidate.name.clone(),
                reason: reason.clone(),
            });
            continue;
        }
        if let Some(reason) = hard_rejection(candidate, policy) {
            excluded.push(ExcludedCandidate {
                executor: candidate.name.clone(),
                reason,
            });
            continue;
        }

        let mut score: i64 = 0;
        let mut reasons: Vec<String> = Vec::new();

        // (1) 能力匹配（关键词 → 能力位需求；保守启发式）
        if requirements.is_empty() {
            reasons.push(format!(
                "任务类别 {}（标签 {category_label}）：规则层未附加能力需求，该项不参与评分",
                kind.label_zh()
            ));
        } else {
            let hits: Vec<&str> = requirements
                .iter()
                .copied()
                .filter(|key| capability_hit(&candidate.capabilities, key))
                .collect();
            let gained = hits.len() as i64 * policy.weight_capability;
            score += gained;
            reasons.push(format!(
                "能力匹配 {}/{}：{}（+{gained}）",
                hits.len(),
                requirements.len(),
                if hits.is_empty() {
                    "无命中项".to_string()
                } else {
                    hits.join("、")
                }
            ));
        }

        // (2) 实现成熟度亲和（仅代码/测试/调试/重构类，附保守性说明）
        if matches!(
            kind,
            TaskKind::Code | TaskKind::Test | TaskKind::Debug | TaskKind::Refactor
        ) && candidate.name == "codex-cli"
        {
            score += policy.weight_affinity;
            reasons.push(format!("{AFFINITY_NOTE}（+{}）", policy.weight_affinity));
        }

        // (3) 空闲优先
        let limit = policy.concurrency_for(&candidate.kind);
        if candidate.active_runs == 0 {
            score += policy.weight_idle;
            reasons.push(format!(
                "空闲（活跃 0/上限 {limit}，+{}）",
                policy.weight_idle
            ));
        } else {
            score += policy.weight_spare;
            reasons.push(format!(
                "有余量（活跃 {}/上限 {limit}，+{}）",
                candidate.active_runs, policy.weight_spare
            ));
        }

        // (4) 最近成功率：查不到 / 样本不足 → 不参与评分（绝不伪造）
        match candidate.outcomes {
            Some(stats) if stats.samples() >= policy.min_history_samples => {
                let rate = stats.succeeded as f64 / stats.samples() as f64;
                let gained = (rate * policy.weight_success_rate as f64).round() as i64;
                score += gained;
                reasons.push(format!(
                    "近期成功率 {:.0}%（成功 {}/失败 {}，+{gained}）",
                    rate * 100.0,
                    stats.succeeded,
                    stats.failed
                ));
            }
            Some(stats) => reasons.push(format!(
                "历史样本不足（{}/{} 条），成功率不参与评分",
                stats.samples(),
                policy.min_history_samples
            )),
            None => reasons.push("无执行历史可查，成功率不参与评分".to_string()),
        }

        // (5) 同类任务粘性（近期同类成功跑过该执行器 → 加分）
        let sticky_hit = request
            .sticky
            .iter()
            .take(policy.sticky_window)
            .any(|record| record.executor == candidate.name && record.category == category_label);
        if sticky_hit {
            score += policy.weight_sticky;
            reasons.push(format!(
                "近期同类任务（{category_label}）曾由该执行器成功完成（+{}）",
                policy.weight_sticky
            ));
        }

        ranked.push(ScoredCandidate {
            executor: candidate.name.clone(),
            score,
            reasons,
            category: category_label.clone(),
        });
    }

    if ranked.is_empty() {
        let mut notes = Vec::new();
        if workspace_reason.is_some() {
            notes.push(format!(
                "工作目录校验未通过：{}",
                if request.workspace.trim().is_empty() {
                    "（未指定）"
                } else {
                    request.workspace.trim()
                }
            ));
        }
        notes.push(format!(
            "候选执行器 {} 个全部被硬过滤排除",
            candidates.len()
        ));
        return RouteOutcome::NoExecutorAvailable(NoExecutorAvailable {
            reasons: excluded,
            notes,
        });
    }

    // 确定性排序：分数降序 → 名称升序（同分可比，UI 复现同一决策）。
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.executor.cmp(&b.executor))
    });

    let selected = ranked.first().cloned().expect("ranked non-empty");
    RouteOutcome::Selected(RoutePlan {
        mode: RouteMode::Scored,
        summary: format!(
            "规则路由选中 {}（{} 分，类别 {category_label}），候选 {} 个 / 排除 {} 个",
            selected.executor,
            selected.score,
            ranked.len(),
            excluded.len()
        ),
        selected: selected.executor,
        ranked,
        excluded,
    })
}

/// 把 [`RoutePlan`] 压成可进事件流/JSONB 的结构（UI 直接展示）。
///
/// 顶层 `category` = 选中候选的类别标签（`payload.routing` 落库后，
/// [`category_from_payload`] 按同一键读回做粘性匹配）。
pub fn plan_to_json(plan: &RoutePlan) -> Value {
    json!({
        "mode": plan.mode.as_str(),
        "selected": plan.selected,
        "category": plan.ranked.first().map(|item| item.category.clone()).unwrap_or_else(|| TaskKind::Generic.as_str().to_string()),
        "summary": plan.summary,
        "ranked": plan.ranked.iter().map(|item| json!({
            "executor": item.executor,
            "score": item.score,
            "category": item.category,
            "reasons": item.reasons,
        })).collect::<Vec<_>>(),
        "excluded": plan.excluded.iter().map(|item| json!({
            "executor": item.executor,
            "reason": item.reason,
        })).collect::<Vec<_>>(),
    })
}

/// 把 [`NoExecutorAvailable`] 压成事件 data（顶层 `mode = "no_executor"`，
/// UI 与 `payload.routing.mode` 同口径区分「路由失败」与「执行失败」）。
pub fn no_executor_to_json(error: &NoExecutorAvailable) -> Value {
    json!({
        "mode": "no_executor",
        "message": error.message(),
        "reasons": error.reasons.iter().map(|item| json!({
            "executor": item.executor,
            "reason": item.reason,
        })).collect::<Vec<_>>(),
        "notes": error.notes,
    })
}

// ═══════════════════════════════════════════════════════════════
// 落库口径 + 快照构造（manager 接线用；仍为纯函数）
// ═══════════════════════════════════════════════════════════════

/// `hub_tasks.payload` 里路由决策的键（`hub_tasks` 没有 reason/score 列，
/// 迁移不可改 → 决策 JSON 落 payload，UI 直接读；完整过程另发 routed 事件）。
pub const PAYLOAD_KEY: &str = "routing";
/// 决策 JSON 里任务类别标签的键（粘性匹配读回）。
pub const LABEL_KEY: &str = "category";

/// 把选中计划写进任务 payload（就地合并；只覆盖 `routing` 键）。
pub fn attach_plan_to_payload(payload: &mut Value, plan: &RoutePlan) {
    if let Some(map) = payload.as_object_mut() {
        map.insert(PAYLOAD_KEY.to_string(), plan_to_json(plan));
    }
}

/// 失败计划（无可用执行器）也留痕，便于 UI 区分「路由失败」与「执行失败」。
pub fn attach_error_to_payload(payload: &mut Value, error: &NoExecutorAvailable) {
    if let Some(map) = payload.as_object_mut() {
        let mut value = no_executor_to_json(error);
        value["mode"] = Value::String("no_executor".to_string());
        map.insert(PAYLOAD_KEY.to_string(), value);
    }
}

/// 从任务 payload 读类别标签（无 → None，调用方退关键词分类）。
pub fn category_from_payload(payload: &Value) -> Option<String> {
    payload
        .get(PAYLOAD_KEY)?
        .get(LABEL_KEY)?
        .as_str()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 构造粘性记录：近期成功任务 → `(类别标签, executor)`，越新越前。
///
/// 标签优先取上次落库的 `payload.routing.category`（与本次比较同口径），
/// 没有（历史任务/未走过路由）则退关键词分类。
pub fn build_sticky_records(
    succeeded_tasks: &[crate::store::TaskRow],
    classifier: &dyn RouteClassifier,
) -> Vec<StickyRecord> {
    succeeded_tasks
        .iter()
        .map(|task| {
            let label = category_from_payload(&task.payload).unwrap_or_else(|| {
                let request = RouteRequest::new(&task.goal, &task.workspace);
                effective_kind(&request, classifier).1
            });
            StickyRecord {
                category: label,
                executor: task.executor.clone(),
            }
        })
        .collect()
}

/// 按执行器聚合最近成败样本（succeeded/failed 之外的状态**不计入**——
/// cancelled / orphaned / recovered_unknown 不是质量信号，绝不混进成功率）。
pub fn build_outcome_map(
    executions: &[crate::store::ExecutionRow],
) -> std::collections::HashMap<String, OutcomeStats> {
    let mut map: std::collections::HashMap<String, OutcomeStats> = std::collections::HashMap::new();
    for execution in executions {
        let entry = map.entry(execution.executor.clone()).or_default();
        match execution.state.as_str() {
            // state 字面量与 `manager::states` 对齐；只认两种质量终态。
            "succeeded" => entry.succeeded += 1,
            "failed" => entry.failed += 1,
            _ => {
                // 其它状态：从 map 里撤掉可能留下的空条目，保持
                // 「无历史 = None」的语义（不参与评分，而不是 0/0）。
                if entry.samples() == 0 {
                    map.remove(&execution.executor);
                }
            }
        }
    }
    map
}

/// 测试支撑（快照构造样板，manager/routing 测试共用；不导出到生产 API 语义）。
#[doc(hidden)]
pub mod tests_support {
    use super::*;

    /// 构造一个候选快照（能力位取 registry 静态表，与 scan 写库口径一致）。
    pub fn snapshot(name: &str, kind: &str) -> ExecutorSnapshot {
        ExecutorSnapshot {
            name: name.to_string(),
            kind: kind.to_string(),
            enabled: true,
            capabilities: crate::registry::capabilities_json(name),
            active_runs: 0,
            outcomes: None,
        }
    }

    pub fn busy(mut snapshot: ExecutorSnapshot, active_runs: usize) -> ExecutorSnapshot {
        snapshot.active_runs = active_runs;
        snapshot
    }

    pub fn disabled(mut snapshot: ExecutorSnapshot) -> ExecutorSnapshot {
        snapshot.enabled = false;
        snapshot
    }

    pub fn with_outcomes(
        mut snapshot: ExecutorSnapshot,
        succeeded: usize,
        failed: usize,
    ) -> ExecutorSnapshot {
        snapshot.outcomes = Some(OutcomeStats { succeeded, failed });
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::tests_support::{busy, disabled, snapshot, with_outcomes};

    fn codex() -> ExecutorSnapshot {
        snapshot("codex-cli", "cli")
    }

    fn opencode() -> ExecutorSnapshot {
        snapshot("opencode", "http")
    }

    fn noop() -> NoopClassifier {
        NoopClassifier
    }

    // ── 类别关键词 ──

    #[test]
    fn detect_kind_priority_and_generic_fallback() {
        assert_eq!(
            detect_task_kind("重构这个模块的鉴权逻辑"),
            TaskKind::Refactor
        );
        assert_eq!(detect_task_kind("fix crash in parser"), TaskKind::Debug);
        assert_eq!(detect_task_kind("补充 unit test 覆盖率"), TaskKind::Test);
        assert_eq!(detect_task_kind("写一份 README 文档"), TaskKind::Docs);
        assert_eq!(detect_task_kind("implement the api"), TaskKind::Code);
        // 判不出来 → Generic（不附加需求，保守）
        assert_eq!(detect_task_kind("随便聊聊天"), TaskKind::Generic);
        // 大小写不敏感
        assert_eq!(detect_task_kind("REFACTOR module"), TaskKind::Refactor);
        // test 优先于 code（词表顺序即优先级）
        assert_eq!(detect_task_kind("为 build 服务添加测试"), TaskKind::Test);
    }

    #[test]
    fn kind_labels_round_trip() {
        for kind in [
            TaskKind::Code,
            TaskKind::Test,
            TaskKind::Debug,
            TaskKind::Refactor,
            TaskKind::Docs,
            TaskKind::Generic,
        ] {
            assert_eq!(TaskKind::from_label(kind.as_str()), Some(kind));
        }
        assert_eq!(TaskKind::from_label("llm_custom_tag"), None);
    }

    #[test]
    fn generic_kind_adds_no_capability_requirements() {
        assert!(capability_requirements(TaskKind::Generic).is_empty());
        assert!(capability_requirements(TaskKind::Code).contains(&"non_interactive"));
    }

    #[test]
    fn noop_classifier_never_opinions() {
        assert_eq!(noop().classify("anything"), None);
        assert_eq!(noop().name(), "noop");
    }

    /// 合成分池用的白名单策略（把 alias 加入可派发集合；其余取默认值）。
    fn alias_policy(names: &[&str]) -> RoutePolicy {
        RoutePolicy::default().with_supported(names)
    }

    /// 合成候选（http kind、别名，能力位取 opencode 表）。
    fn snapshot_alias(name: &str, active_runs: usize) -> ExecutorSnapshot {
        ExecutorSnapshot {
            name: name.to_string(),
            kind: "http".to_string(),
            enabled: true,
            capabilities: crate::registry::capabilities_json("opencode"),
            active_runs,
            outcomes: None,
        }
    }

    // ── 硬过滤：离线 / 禁用 / 无 adapter / 并发满 ──

    #[test]
    fn disabled_executor_is_hard_rejected() {
        let policy = RoutePolicy::default();
        let reason = hard_rejection(&disabled(codex()), &policy).expect("禁用必须排除");
        assert!(reason.contains("已禁用"), "{reason}");
    }

    #[test]
    fn executor_without_adapter_is_honestly_excluded() {
        let policy = RoutePolicy::default();
        let reason = hard_rejection(&snapshot("claude-code", "cli"), &policy).expect("应排除");
        assert!(reason.contains("专用适配器"), "{reason}");
        assert!(hard_rejection(&snapshot("hermes", "cli"), &policy).is_some());
        assert!(hard_rejection(&codex(), &policy).is_none());
        assert!(hard_rejection(&opencode(), &policy).is_none());
    }

    #[test]
    fn capacity_only_requires_saturation_to_be_the_only_reason() {
        let policy = RoutePolicy::default();
        let saturated =
            hard_rejection(&busy(codex(), policy.concurrency_cli), &policy).expect("并发满应排除");
        assert!(saturated.starts_with(SATURATION_PREFIX), "{saturated}");

        let only = NoExecutorAvailable {
            reasons: vec![ExcludedCandidate {
                executor: "codex-cli".into(),
                reason: saturated,
            }],
            notes: Vec::new(),
        };
        assert!(only.capacity_only(), "全部候选都只是并发满 → 瞬时容量");

        let mixed = NoExecutorAvailable {
            reasons: vec![
                ExcludedCandidate {
                    executor: "codex-cli".into(),
                    reason: format!("{SATURATION_PREFIX}（活跃 1/上限 1）"),
                },
                ExcludedCandidate {
                    executor: "opencode".into(),
                    reason: "已禁用（hub_executors.enabled=false）".into(),
                },
            ],
            notes: Vec::new(),
        };
        assert!(!mixed.capacity_only(), "还有结构性原因时不能只当成容量");

        // 全部候选被硬过滤时 route() 会补一条通用说明，不能因此判成结构性原因。
        let generic_note = NoExecutorAvailable {
            reasons: vec![ExcludedCandidate {
                executor: "codex-cli".into(),
                reason: format!("{SATURATION_PREFIX}（活跃 1/上限 1）"),
            }],
            notes: vec!["候选执行器 1 个全部被硬过滤排除".into()],
        };
        assert!(generic_note.capacity_only());

        let empty = NoExecutorAvailable {
            reasons: Vec::new(),
            notes: Vec::new(),
        };
        assert!(!empty.capacity_only(), "没有候选原因不是容量问题");
    }

    #[test]
    fn saturated_concurrency_is_excluded_with_reason() {
        let policy = RoutePolicy::default();
        let reason =
            hard_rejection(&busy(codex(), policy.concurrency_cli), &policy).expect("并发满");
        assert!(reason.contains("并发已满"), "{reason}");
        assert!(reason.contains("上限 1"), "{reason}");
        // http 型上限 2：活跃 1 仍可
        assert!(hard_rejection(&busy(opencode(), 1), &policy).is_none());
        assert!(hard_rejection(&busy(opencode(), 2), &policy).is_some());
    }

    #[test]
    fn all_offline_or_saturated_yields_no_executor_with_reasons() {
        let request = RouteRequest::new("implement feature", "/tmp");
        let candidates = vec![
            disabled(codex()),
            busy(opencode(), 2),
            snapshot("hermes", "cli"),
        ];
        let outcome = route(&request, &candidates, &noop(), &RoutePolicy::default());
        let RouteOutcome::NoExecutorAvailable(error) = &outcome else {
            panic!("全部不可用时应返回 NoExecutorAvailable，实际 {outcome:?}");
        };
        // 每个候选都有中文原因
        let names: Vec<&str> = error
            .reasons
            .iter()
            .map(|item| item.executor.as_str())
            .collect();
        assert_eq!(names, vec!["codex-cli", "opencode", "hermes"]);
        let message = error.message();
        assert!(message.starts_with("无可用执行器："), "{message}");
        assert!(message.contains("已禁用"), "{message}");
        assert!(message.contains("并发已满"), "{message}");
        assert!(message.contains("专用适配器"), "{message}");
    }

    #[test]
    fn missing_workspace_excludes_every_candidate() {
        let request = RouteRequest::new("implement feature", "/no/such/dir").workspace_status(
            WorkspaceStatus::Missing("'/no/such/dir' 不存在或不可访问".into()),
        );
        let outcome = route(
            &request,
            &[codex(), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        let RouteOutcome::NoExecutorAvailable(error) = &outcome else {
            panic!("workspace 非法应报错");
        };
        assert_eq!(error.reasons.len(), 2);
        assert!(
            error.message().contains("工作目录不受信或不存在"),
            "{}",
            error.message()
        );
        assert!(
            error
                .notes
                .iter()
                .any(|note| note.contains("全部被硬过滤排除"))
        );
    }

    // ── 显式指定 ──

    #[test]
    fn explicit_executor_skips_scoring_and_records_reason() {
        // opencode 空闲分更高，但显式指定 codex → 直选，不评分。
        let request = RouteRequest::new("implement feature", "/tmp").explicit_executor("codex-cli");
        let outcome = route(
            &request,
            &[busy(codex(), 0), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!("显式指定应直选");
        };
        assert_eq!(plan.mode, RouteMode::Explicit);
        assert_eq!(plan.selected, "codex-cli");
        assert!(
            plan.ranked[0].reasons[0].contains("用户显式指定"),
            "{:?}",
            plan.ranked[0].reasons
        );
        assert_eq!(plan.ranked[0].score, 0, "直选不得伪装成评分结果");
        assert!(plan.summary.contains("用户显式指定"));
    }

    #[test]
    fn explicit_auto_keyword_falls_through_to_scoring() {
        for token in ["auto", "AUTO", "自动", "", "  "] {
            assert!(is_auto_selection(token), "{token} 应视为自动选择");
        }
        assert!(!is_auto_selection("codex-cli"));
        let request = RouteRequest::new("implement feature", "/tmp").explicit_executor("auto");
        let outcome = route(
            &request,
            &[codex(), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        assert_eq!(
            outcome.plan().map(|plan| plan.mode),
            Some(RouteMode::Scored)
        );
    }

    #[test]
    fn explicit_but_offline_errors_with_reason() {
        let request = RouteRequest::new("g", "/tmp").explicit_executor("cursor-agent");
        let outcome = route(
            &request,
            &[codex(), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        let RouteOutcome::NoExecutorAvailable(error) = &outcome else {
            panic!("指定的执行器不在注册表 → 应报错");
        };
        assert_eq!(error.reasons[0].executor, "cursor-agent");
        assert!(
            error.reasons[0].reason.contains("未探测到"),
            "{:?}",
            error.reasons
        );
        assert!(error.notes[0].contains("用户显式指定的执行器不可用"));
    }

    #[test]
    fn explicit_with_empty_registry_direct_selects_unverified() {
        let request = RouteRequest::new("g", "/tmp").explicit_executor("claude-code");
        let outcome = route(&request, &[], &noop(), &RoutePolicy::default());
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!("空注册表下显式指定沿用既有 CLI 行为直选");
        };
        assert_eq!(plan.selected, "claude-code");
        assert!(plan.summary.contains("未核验在线性"), "{}", plan.summary);
    }

    // ── 空注册表自动路由 ──

    #[test]
    fn empty_registry_auto_route_errors_unless_fallback_enabled() {
        let request = RouteRequest::new("implement feature", "/tmp");
        // 默认（禁猜）：报错并给出可操作说明。
        let outcome = route(&request, &[], &noop(), &RoutePolicy::default());
        let RouteOutcome::NoExecutorAvailable(error) = &outcome else {
            panic!("空注册表默认应诚实报错，实际 {outcome:?}");
        };
        assert!(error.message().contains("hub scan"), "{}", error.message());
        // 开启回退策略后 → 回退值仍自证「未核验在线性」，不伪装成探测结论。
        let policy = RoutePolicy {
            fallback_to_default_when_unscanned: true,
            ..RoutePolicy::default()
        };
        let outcome = route(&request, &[], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.mode, RouteMode::FallbackUnscanned);
        assert_eq!(plan.selected, UNSCANNED_FALLBACK_EXECUTOR);
        assert!(plan.summary.contains("在线性未核验"), "{}", plan.summary);
        // 回退开启但 workspace 非法 → 回退无意义，如实报错。
        let bad = RouteRequest::new("implement feature", "/no/such")
            .workspace_status(WorkspaceStatus::Missing("不存在".into()));
        let outcome = route(&bad, &[], &noop(), &policy);
        assert!(matches!(outcome, RouteOutcome::NoExecutorAvailable(_)));
    }

    #[test]
    fn scoring_prefers_idle_capable_executor() {
        // opencode 空闲 + 有余量：codex 能力 3 项命中(+9) 亲和(+2) 空闲(+4) = 15
        // opencode 能力 non_interactive+structured(+6) 空闲(+4) = 10
        // → codex 胜出（Code 类要求 worktree，opencode 无该项）
        let request = RouteRequest::new("实现一个功能", "/tmp");
        let outcome = route(
            &request,
            &[opencode(), codex()],
            &noop(),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!("应有可用候选");
        };
        assert_eq!(plan.selected, "codex-cli");
        assert_eq!(plan.mode, RouteMode::Scored);
        assert_eq!(plan.ranked.len(), 2);
        assert!(plan.ranked[0].score > plan.ranked[1].score);
    }

    #[test]
    fn idle_beats_busy_when_capabilities_tie() {
        // 同 kind、同能力表：活跃 1 的（有余量 +1）输给完全空闲的（+4）。
        let policy = alias_policy(&["aaa"]);
        let busy_one = snapshot_alias("aaa", 1);
        let idle = opencode();
        let request = RouteRequest::new("写文档 doc", "/tmp");
        let outcome = route(&request, &[busy_one, idle.clone()], &noop(), &policy);
        assert_eq!(outcome.selected(), Some("opencode"), "空闲者胜出");
        // 反向输入顺序，结论不变（稳定性）
        let flipped = route(
            &request,
            &[idle, snapshot_alias("aaa", 1)],
            &noop(),
            &policy,
        );
        assert_eq!(flipped.selected(), Some("opencode"));
    }

    #[test]
    fn tie_scores_sort_deterministically_by_name() {
        // 两个能力/负载完全相同的候选（不同名）：同分 → 名称升序稳定。
        let policy = alias_policy(&["zeta", "alpha"]);
        let x = snapshot_alias("zeta", 0);
        let y = snapshot_alias("alpha", 0);
        let request = RouteRequest::new("random text without keywords", "/tmp");
        let first = route(&request, &[x.clone(), y.clone()], &noop(), &policy);
        let second = route(&request, &[y.clone(), x.clone()], &noop(), &policy);
        let (RouteOutcome::Selected(p1), RouteOutcome::Selected(p2)) = (&first, &second) else {
            panic!();
        };
        assert_eq!(p1.selected, "alpha", "同分必须选名称字典序小者");
        assert_eq!(p1.ranked, p2.ranked, "输入顺序不得影响结果（排序稳定性）");
        assert_eq!(p1.ranked[0].score, p1.ranked[1].score);
    }

    #[test]
    fn history_used_only_when_enough_samples_and_never_fabricated() {
        let policy = RoutePolicy::default();
        // 无历史 → 理由明说「不参与评分」
        let request = RouteRequest::new("写文档", "/tmp");
        let outcome = route(&request, &[opencode()], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert!(
            plan.ranked[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("不参与评分")),
            "{:?}",
            plan.ranked[0].reasons
        );
        // 样本不足（2 < 3）→ 同样不参与
        let thin = with_outcomes(opencode(), 2, 0);
        let outcome = route(&request, &[thin], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert!(
            plan.ranked[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("历史样本不足"))
        );
        // 样本足够：100% 成功率加分 = weight_success_rate
        let good = with_outcomes(opencode(), 5, 0);
        let outcome = route(&request, &[good], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        let reasons = &plan.ranked[0].reasons;
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("近期成功率 100%")),
            "{reasons:?}"
        );
    }

    #[test]
    fn success_rate_can_flip_a_tie() {
        let policy = alias_policy(&["aaa", "bbb"]);
        let mut worse = snapshot_alias("aaa", 0);
        worse.outcomes = Some(OutcomeStats {
            succeeded: 1,
            failed: 4,
        });
        let mut better = snapshot_alias("bbb", 0);
        better.outcomes = Some(OutcomeStats {
            succeeded: 5,
            failed: 0,
        });
        let request = RouteRequest::new("写文档", "/tmp");
        let outcome = route(&request, &[better.clone(), worse.clone()], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.selected, "bbb");
        // 去掉成功率则同分回到名称序 → 证明该项确实在起作用
        let policy_no_history = RoutePolicy {
            min_history_samples: 100,
            ..policy
        };
        let outcome = route(&request, &[better, worse], &noop(), &policy_no_history);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(
            plan.selected, "aaa",
            "样本阈值提高后成功率失效 → 名称序胜出"
        );
    }

    #[test]
    fn sticky_category_bonus() {
        let policy = alias_policy(&["aaa", "bbb"]);
        let a = snapshot_alias("aaa", 0);
        let b = snapshot_alias("bbb", 0);
        let request = RouteRequest::new("写文档", "/tmp").sticky(vec![StickyRecord {
            category: "docs".into(),
            executor: "bbb".into(),
        }]);
        let outcome = route(&request, &[a.clone(), b.clone()], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.selected, "bbb", "同类成功记录应加分");
        assert!(
            plan.ranked[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("近期同类任务"))
        );
        // 不同类别的粘性记录不加给「docs」任务
        let other = RouteRequest::new("写文档", "/tmp").sticky(vec![StickyRecord {
            category: "code".into(),
            executor: "bbb".into(),
        }]);
        let outcome = route(&other, &[a, b], &noop(), &policy);
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.selected, "aaa", "类别不同的粘性不生效 → 回到名称序");
    }

    #[test]
    fn classifier_label_overrides_keywords_and_unknown_labels_are_conservative() {
        struct Fixed(&'static str);
        impl RouteClassifier for Fixed {
            fn classify(&self, _goal: &str) -> Option<String> {
                Some(self.0.to_string())
            }
            fn name(&self) -> &str {
                "fixed-llm-stub"
            }
        }
        // 文本像 docs，但分类器说是 code → 附加 code 的能力需求（codex 占优）。
        let request = RouteRequest::new("写一份 README 文档", "/tmp");
        let outcome = route(
            &request,
            &[codex(), opencode()],
            &Fixed("code"),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.ranked[0].category, "code");
        assert_eq!(plan.selected, "codex-cli");
        // 调用方显式 category 优先级高于分类器。
        let request = RouteRequest::new("写一份 README 文档", "/tmp").category("docs");
        let outcome = route(
            &request,
            &[codex(), opencode()],
            &Fixed("code"),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(
            plan.ranked[0].category, "docs",
            "调用方 category 应压过分类器"
        );
        // 未知标签（无调用方 category 时）→ Generic（不附加需求），但标签原样保留供粘性匹配。
        let raw = RouteRequest::new("写一份 README 文档", "/tmp");
        let outcome = route(
            &raw,
            &[codex()],
            &Fixed("llm_custom_tag"),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        assert_eq!(plan.ranked[0].category, "llm_custom_tag");
        assert!(
            plan.ranked[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("未附加能力需求"))
        );
    }

    #[test]
    fn timeout_preference_does_not_change_scores_phase_one() {
        let base = RouteRequest::new("实现功能", "/tmp");
        let with_timeout = RouteRequest::new("实现功能", "/tmp").timeout(30);
        let a = route(
            &base,
            &[codex(), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        let b = route(
            &with_timeout,
            &[codex(), opencode()],
            &noop(),
            &RoutePolicy::default(),
        );
        assert_eq!(a, b, "第一期 timeout 仅为占位，不得影响评分");
    }

    #[test]
    fn plan_json_shape_is_ui_friendly() {
        let request = RouteRequest::new("implement", "/tmp").explicit_executor("codex-cli");
        let outcome = route(
            &request,
            &[codex(), disabled(opencode())],
            &noop(),
            &RoutePolicy::default(),
        );
        let RouteOutcome::Selected(plan) = &outcome else {
            panic!();
        };
        let value = plan_to_json(plan);
        assert_eq!(value["mode"], "explicit");
        assert_eq!(value["selected"], "codex-cli");
        assert!(value["ranked"].as_array().unwrap().len() == 1);
        assert!(value["summary"].as_str().unwrap().contains("用户显式指定"));
        let error = NoExecutorAvailable {
            reasons: vec![ExcludedCandidate {
                executor: "x".into(),
                reason: "已禁用".into(),
            }],
            notes: vec!["备注".into()],
        };
        let value = no_executor_to_json(&error);
        assert_eq!(value["reasons"][0]["executor"], "x");
        assert!(value["message"].as_str().unwrap().contains("备注"));
    }

    #[test]
    fn workspace_status_checks_real_fs() {
        // 真实目录 → Ok；不存在 → Missing（中文）
        let dir = std::env::temp_dir();
        assert_eq!(
            workspace_status(&dir.to_string_lossy()),
            WorkspaceStatus::Ok
        );
        let bad = workspace_status("/definitely/not/a/path/xyz");
        assert!(bad.rejection().is_some());
        assert!(
            workspace_status("").rejection().is_some(),
            "空 workspace 视为未指定"
        );
    }

    // 真实库路径：路由快照读 hub_executors / hub_executions / hub_tasks。
    // 与 store.rs / lib.rs 现有做法对齐（一次性 PG + #[ignore]，CI 默认跳过）。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn decide_executor_reads_real_store_snapshots() {
        use crate::TaskStatus;
        use crate::manager::{RouteDecision, decide_executor};
        use crate::store::{HubStore, NewTask, PgStore};

        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = crate::store::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let store = PgStore::new(pool);

        // 登记两个执行器 + 一条 succeeded 历史（opencode）→ docs 任务应选
        // opencode（成功率 + 粘性；能力打平）。
        for (name, kind) in [("codex-cli", "cli"), ("opencode", "http")] {
            store
                .upsert_executor(&crate::store::ExecutorRow {
                    name: name.into(),
                    kind: kind.into(),
                    path: format!("/usr/bin/{name}"),
                    version: "test".into(),
                    enabled: true,
                    capabilities: crate::registry::capabilities_json(name),
                    updated_at: chrono::Utc::now(),
                })
                .await
                .unwrap();
        }
        let task = NewTask {
            id: uuid::Uuid::new_v4(),
            goal: "写一份说明文档".into(),
            workspace: "/tmp".into(),
            executor: "opencode".into(),
            model: None,
            source: "hub".into(),
            payload: serde_json::json!({}),
            idempotency_key: Some("routing-history-1".into()),
        };
        store.insert_task(&task).await.unwrap();
        store
            .set_task_status(task.id, TaskStatus::Running, None, None)
            .await
            .unwrap();
        let execution = crate::store::NewExecution {
            id: uuid::Uuid::new_v4(),
            task_id: task.id,
            executor: "opencode".into(),
            state: crate::manager::states::RUNNING.into(),
        };
        store.insert_execution(&execution).await.unwrap();
        store
            .update_execution(
                execution.id,
                crate::manager::states::SUCCEEDED,
                None,
                None,
                Some(0),
                None,
                false,
            )
            .await
            .unwrap();
        store
            .set_task_status(task.id, TaskStatus::Succeeded, None, None)
            .await
            .unwrap();

        let workspace = std::env::temp_dir().to_string_lossy().into_owned();
        let policy = RoutePolicy::default();
        let decision = decide_executor(
            &store,
            &NoopClassifier,
            &policy,
            "写一份说明文档",
            &workspace,
        )
        .await
        .unwrap();
        let RouteDecision::Selected(plan) = decision else {
            panic!("两个候选均可用时应选中");
        };
        assert_eq!(plan.selected, "opencode", "成功率 + 粘性应抬升 opencode");
        // 成功率来自真实历史行（3 条以下样本不足 → 这里 1 条：应标「样本不足」
        // 但粘性仍生效。断言理由文本诚实。
        let reasons = plan
            .ranked
            .iter()
            .find(|item| item.executor == "opencode")
            .unwrap()
            .reasons
            .join(" / ");
        assert!(
            reasons.contains("近期成功率") || reasons.contains("历史样本不足"),
            "{reasons}"
        );
        assert!(reasons.contains("近期同类任务"), "{reasons}");
    }
}
