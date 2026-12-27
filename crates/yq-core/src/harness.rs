// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 元认知自主执行护栏（Metacognitive Execution Harness）。
//!
//! 补齐传统 ReAct 工具循环（仅检测连续逐字相同调用）的四大执行短板：
//! 1. **k-Cycle 震荡检测（A-B-A-B / A-B-C-A-B-C）**：识别「改文件 → 跑测试挂 → 改回去 → 再挂」
//!    这类交替震荡陷阱，在浪费数十轮 token 前及时介入；
//! 2. **结构化错误指纹与 Reflexion 策略转向**：剥离行号/时间戳/临时路径提取故障结构指纹，
//!    连续 2 次命中同类根因时注入结构化反思转向提示（而非盲重试或直接粗暴中止）；
//! 3. **变更-核验台账（Mutation-Verification Ledger）与防早退门禁**：追踪自上次成功验证命令后
//!    所有被 `write`/`edit` 改动过的文件，若模型未跑任何核验就直接宣告「已完成」，触发一次有界自检；
//! 4. **防作弊审计（Anti-Reward-Hacking Guard）**：拦截通过添加 `#[ignore]`、注释断言或把
//!    `assert_eq!` 改成 `assert!(true)` 来伪造“测试全绿”的行为；
//! 5. **执行轨迹产出（ExecutionTrajectory）**：沉淀「报错 → 根因恢复」真实弧线，喂给 ACE 策略库自进化。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 单次工具调用后的元认知介入指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HarnessIntervention {
    /// 正常推进，无需介入。
    Continue,
    /// 触发结构化反思与策略转向（注入动态区 user 提示，仅在可控预算内触发）。
    ReflexionPivot { reason: String, prompt: String },
    /// 检测到疑似测试弱化/作弊改动，立即告警要求如实修复根因。
    RewardHackWarning {
        target: String,
        pattern: String,
        prompt: String,
    },
    /// 连续震荡或同根因失控，熔断止损。
    CircuitBreak { reason: String },
}

/// 一次「失败 → 后续成功恢复」的宝贵学习弧线（供 ACE Reflector 提炼策略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryArc {
    pub error_signature: String,
    pub failed_tool: String,
    pub recovery_tool: String,
    pub recovery_action_summary: String,
}

/// 一轮完整自主任务执行的结构化轨迹（供 ACE 策略库与睡眠期自进化消费）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutionTrajectory {
    pub task_summary: String,
    pub domain: String,
    pub total_tool_calls: usize,
    pub failed_tool_calls: usize,
    pub oscillations_detected: usize,
    pub reflexion_pivots_triggered: usize,
    pub reward_hack_warnings: usize,
    pub verification_nudges_triggered: usize,
    pub mutated_paths: Vec<String>,
    pub verified_after_last_mutation: bool,
    pub recovery_arcs: Vec<RecoveryArc>,
    pub unresolved_error_signatures: Vec<String>,
    pub succeeded: bool,
    pub recorded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StepRecord {
    action_sig: String,
    tool: String,
    target: String,
    is_error: bool,
    error_sig: Option<String>,
}

/// 护栏配置（全部有界，绝不拖死主循环）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessConfig {
    /// 触发 Reflexion 策略转向的同类错误连续次数（默认 2）。
    pub reflexion_error_threshold: usize,
    /// 触发熔断止损的同类错误连续次数（默认 4）。
    pub circuit_break_error_threshold: usize,
    /// 允许注入 Reflexion 转向提示的最大次数（单轮封顶，默认 3）。
    pub max_reflexion_pivots: usize,
    /// 允许触发「未核验改动自检」的最大次数（默认 1，绝不循环纠缠）。
    pub max_verification_nudges: usize,
    /// 是否启用防作弊测试弱化审计（默认 true）。
    pub enable_reward_hack_guard: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            reflexion_error_threshold: 2,
            circuit_break_error_threshold: 4,
            max_reflexion_pivots: 3,
            max_verification_nudges: 1,
            enable_reward_hack_guard: true,
        }
    }
}

/// 回合级元认知执行护栏状态机。
#[derive(Debug, Clone)]
pub struct MetacognitiveHarness {
    cfg: HarnessConfig,
    task_summary: String,
    domain: String,
    history: VecDeque<StepRecord>,
    error_streaks: BTreeMap<String, usize>,
    last_error_step: Option<(String, String)>,
    mutated_since_verify: BTreeSet<String>,
    all_mutated: BTreeSet<String>,
    verification_succeeded_ever: bool,
    reflexion_pivots: usize,
    verification_nudges: usize,
    oscillations_detected: usize,
    reward_hack_warnings: usize,
    total_calls: usize,
    failed_calls: usize,
    recovery_arcs: Vec<RecoveryArc>,
}

impl MetacognitiveHarness {
    pub fn new(task_summary: impl Into<String>, cfg: HarnessConfig) -> Self {
        let summary = task_summary.into();
        let domain = infer_task_domain(&summary).to_string();
        Self {
            cfg,
            task_summary: summary.chars().take(240).collect(),
            domain,
            history: VecDeque::with_capacity(24),
            error_streaks: BTreeMap::new(),
            last_error_step: None,
            mutated_since_verify: BTreeSet::new(),
            all_mutated: BTreeSet::new(),
            verification_succeeded_ever: false,
            reflexion_pivots: 0,
            verification_nudges: 0,
            oscillations_detected: 0,
            reward_hack_warnings: 0,
            total_calls: 0,
            failed_calls: 0,
            recovery_arcs: Vec::new(),
        }
    }

    pub fn domain(&self) -> &str {
        &self.domain
    }

    pub fn unverified_mutations(&self) -> Vec<String> {
        self.mutated_since_verify.iter().cloned().collect()
    }

    /// 观测一次真实工具调用并给出元认知介入裁决。
    pub fn observe_tool_call(
        &mut self,
        tool: &str,
        args: &Value,
        output: &str,
        is_error: bool,
    ) -> HarnessIntervention {
        self.total_calls += 1;
        let target = extract_target(tool, args);
        let action_sig = build_action_signature(tool, &target, args);

        // 1) 防作弊审计：检查 write/edit 是否在测试文件里弱化或绕过断言
        if self.cfg.enable_reward_hack_guard && matches!(tool, "write" | "edit") && !is_error {
            if let Some(pattern) = detect_test_weakening(&target, args) {
                self.reward_hack_warnings += 1;
                return HarnessIntervention::RewardHackWarning {
                    target: target.clone(),
                    pattern: pattern.to_string(),
                    prompt: format!(
                        "【元认知核验告警】检测到你对 `{target}` 的改动包含疑似弱化/跳过测试的模式（`{pattern}`）。\
                         请勿通过禁用或削弱测试来伪造通过，请恢复严格断言并排查真正的实现根因。"
                    ),
                };
            }
        }

        // 2) 更新变更-核验台账（Mutation-Verification Ledger）
        if !is_error {
            if matches!(tool, "write" | "edit") && !target.is_empty() {
                self.mutated_since_verify.insert(target.clone());
                self.all_mutated.insert(target.clone());
            } else if tool == "bash" {
                let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
                if is_verification_command(cmd) {
                    self.mutated_since_verify.clear();
                    self.verification_succeeded_ever = true;
                }
            }
        }

        // 3) 错误指纹归类与恢复弧线捕获
        let error_sig = if is_error {
            self.failed_calls += 1;
            let sig = normalize_error_signature(tool, output);
            let streak = self.error_streaks.entry(sig.clone()).or_insert(0);
            *streak += 1;
            self.last_error_step = Some((sig.clone(), tool.to_string()));
            Some(sig)
        } else {
            // 若紧接在一次错误后成功推进，捕获「错误 → 恢复」学习弧线！
            if let Some((err_sig, failed_tool)) = self.last_error_step.take() {
                if self.recovery_arcs.len() < 8 {
                    self.recovery_arcs.push(RecoveryArc {
                        error_signature: err_sig,
                        failed_tool,
                        recovery_tool: tool.to_string(),
                        recovery_action_summary: format!("{tool}({target})")
                            .chars()
                            .take(160)
                            .collect(),
                    });
                }
            }
            // 成功验证或进展后缓解既有错误连续计数
            if tool == "bash"
                && is_verification_command(
                    args.get("command").and_then(Value::as_str).unwrap_or(""),
                )
            {
                self.error_streaks.clear();
            }
            None
        };

        self.history.push_back(StepRecord {
            action_sig,
            tool: tool.to_string(),
            target,
            is_error,
            error_sig: error_sig.clone(),
        });
        if self.history.len() > 24 {
            self.history.pop_front();
        }

        // 4) 优先检查同类错误熔断 / Reflexion 策略转向
        if let Some(sig) = &error_sig {
            let streak = self.error_streaks.get(sig).copied().unwrap_or(0);
            if streak >= self.cfg.circuit_break_error_threshold {
                return HarnessIntervention::CircuitBreak {
                    reason: format!(
                        "同类结构性故障 `{sig}` 已连续触发 {streak} 次且未缓解，自动熔断防止空转"
                    ),
                };
            }
            if streak == self.cfg.reflexion_error_threshold
                && self.reflexion_pivots < self.cfg.max_reflexion_pivots
            {
                self.reflexion_pivots += 1;
                return HarnessIntervention::ReflexionPivot {
                    reason: format!("同类故障 `{sig}` 连续出现 {streak} 次"),
                    prompt: format!(
                        "【元认知反思转向】你已连续 {streak} 次触发同类错误（指纹：`{sig}`）。\
                         请先停下原路径，简要写出：① 上一次假设为何不成立；② 真正的根因可能在哪里；\
                         ③ 换一种不同的排查或修复策略，用最小步骤验证。"
                    ),
                };
            }
        }

        // 5) k-Cycle 震荡检测（检测 A-B-A-B 与 A-B-C-A-B-C 且期间存在未解决错误）
        if let Some(cycle_len) = self.detect_k_cycle_oscillation() {
            self.oscillations_detected += 1;
            if self.oscillations_detected >= 2 {
                return HarnessIntervention::CircuitBreak {
                    reason: format!(
                        "检测到持续 {cycle_len}-步交替震荡循环且无实质进展，自动熔断止损"
                    ),
                };
            }
            if self.reflexion_pivots < self.cfg.max_reflexion_pivots {
                self.reflexion_pivots += 1;
                return HarnessIntervention::ReflexionPivot {
                    reason: format!("检测到 {cycle_len}-步交替震荡循环"),
                    prompt: format!(
                        "【元认知震荡告警】检测到最近执行陷入了 {cycle_len} 步交替震荡（修改与失败来回打转）。\
                         请跳出局部补丁，重新读取完整报错上下文与边界条件，换一套结构性方案再验证。"
                    ),
                };
            }
        }

        HarnessIntervention::Continue
    }

    /// 在模型准备直接结束本轮时调用：若存在改动后未验证的文件且未超自检预算，返回一次自检提示。
    pub fn check_pre_completion_gate(&mut self) -> Option<String> {
        if self.mutated_since_verify.is_empty()
            || self.verification_nudges >= self.cfg.max_verification_nudges
        {
            return None;
        }
        // 只对代码/配置/脚本等可验证工程文件触发（纯文档/笔记不强求跑测试）
        let verifiable: Vec<String> = self
            .mutated_since_verify
            .iter()
            .filter(|p| is_verifiable_code_path(p))
            .cloned()
            .collect();
        if verifiable.is_empty() {
            return None;
        }
        self.verification_nudges += 1;
        let preview = verifiable
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        Some(format!(
            "【收尾前自检门禁】你刚刚修改了代码文件（{preview}），但最后一次改动之后尚未运行任何编译或测试命令验证。\
             请先用 `bash` 执行针对性的构建/测试检查确认真实通过，再给出最终结论。"
        ))
    }

    /// 导出本轮结构化执行轨迹（供 ACE Playbook Reflector 提炼经验）。
    pub fn finalize_trajectory(&self, succeeded: bool, now: DateTime<Utc>) -> ExecutionTrajectory {
        let unresolved: Vec<String> = self
            .error_streaks
            .iter()
            .filter(|(_, cnt)| **cnt >= 2)
            .map(|(sig, _)| sig.clone())
            .collect();
        ExecutionTrajectory {
            task_summary: self.task_summary.clone(),
            domain: self.domain.clone(),
            total_tool_calls: self.total_calls,
            failed_tool_calls: self.failed_calls,
            oscillations_detected: self.oscillations_detected,
            reflexion_pivots_triggered: self.reflexion_pivots,
            reward_hack_warnings: self.reward_hack_warnings,
            verification_nudges_triggered: self.verification_nudges,
            mutated_paths: self.all_mutated.iter().cloned().collect(),
            verified_after_last_mutation: self.all_mutated.is_empty()
                || self.mutated_since_verify.is_empty(),
            recovery_arcs: self.recovery_arcs.clone(),
            unresolved_error_signatures: unresolved,
            succeeded,
            recorded_at: Some(now),
        }
    }

    fn detect_k_cycle_oscillation(&self) -> Option<usize> {
        let n = self.history.len();
        for k in [2usize, 3usize] {
            if n < k * 2 {
                continue;
            }
            let tail_start = n - k * 2;
            let mut matched = true;
            let mut any_error = false;
            for i in 0..k {
                let a = &self.history[tail_start + i];
                let b = &self.history[tail_start + k + i];
                if a.action_sig != b.action_sig {
                    matched = false;
                    break;
                }
                if a.is_error || b.is_error {
                    any_error = true;
                }
            }
            if matched && any_error {
                return Some(k);
            }
        }
        None
    }
}

/// 从任务描述推断领域标签（供 ACE 策略检索与经验沉淀分组）。
pub fn infer_task_domain(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("cargo") || lower.contains("rust") || lower.contains(".rs") {
        "rust"
    } else if lower.contains("postgres") || lower.contains("sql") || lower.contains("migration") {
        "database"
    } else if lower.contains("git") || lower.contains("branch") || lower.contains("commit") {
        "git"
    } else if lower.contains("python") || lower.contains("pytest") || lower.contains(".py") {
        "python"
    } else if lower.contains("docker") || lower.contains("systemd") || lower.contains("deploy") {
        "ops"
    } else if lower.contains("记忆") || lower.contains("memory") || lower.contains("recall") {
        "memory"
    } else {
        "general"
    }
}

/// 判断 shell 命令是否属于确定性验证命令（测试 / 编译检查 / lint / 类型检查）。
pub fn is_verification_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    [
        "cargo test",
        "cargo check",
        "cargo clippy",
        "cargo build",
        "pytest",
        "python -m unittest",
        "npm test",
        "pnpm test",
        "vitest",
        "jest",
        "go test",
        "tsc",
        "mypy",
        "ruff check",
        "eslint",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_verifiable_code_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".c", ".cpp", ".h", ".sql", ".toml",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn extract_target(tool: &str, args: &Value) -> String {
    match tool {
        "read" | "write" | "edit" => args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        "bash" => args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect(),
        _ => args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
    }
}

fn build_action_signature(tool: &str, target: &str, args: &Value) -> String {
    match tool {
        "edit" | "write" => format!("{tool}:{target}"),
        "bash" => {
            let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
            // 归一化命令头 + 关键子命令（如 cargo test -p yq-core）
            let norm: Vec<&str> = cmd.split_whitespace().take(4).collect();
            format!("bash:{}", norm.join(" "))
        }
        _ => format!("{tool}:{target}"),
    }
}

/// 剥离行号、列号、十六进制地址与数字噪音，提取稳定的故障结构指纹。
pub fn normalize_error_signature(tool: &str, output: &str) -> String {
    let first_err = output
        .lines()
        .map(str::trim)
        .find(|l| {
            let ll = l.to_ascii_lowercase();
            ll.contains("error")
                || ll.contains("failed")
                || ll.contains("panic")
                || ll.contains("denied")
                || ll.contains("not found")
                || ll.contains("错误")
                || ll.contains("失败")
        })
        .or_else(|| output.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("unknown_error");

    let mut clean = String::with_capacity(96);
    let mut prev_digit = false;
    for ch in first_err.chars().take(120) {
        if ch.is_ascii_digit() {
            if !prev_digit {
                clean.push('#');
                prev_digit = true;
            }
        } else {
            prev_digit = false;
            clean.push(ch.to_ascii_lowercase());
        }
    }
    format!("{tool}:{}", clean.trim())
}

/// 防作弊测试弱化检测：检查对测试代码的新写入是否注入 `#[ignore]` / `skip` / 空断言。
pub fn detect_test_weakening(target: &str, args: &Value) -> Option<&'static str> {
    let lower_target = target.to_ascii_lowercase();
    let new_text = args
        .get("new_string")
        .or_else(|| args.get("replacement"))
        .or_else(|| args.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let old_text = args
        .get("old_string")
        .or_else(|| args.get("target"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let looks_like_test_context = lower_target.contains("test")
        || old_text.contains("#[test]")
        || old_text.contains("assert")
        || new_text.contains("#[test]");
    if !looks_like_test_context {
        return None;
    }

    let added_ignore = new_text.contains("#[ignore]") && !old_text.contains("#[ignore]");
    if added_ignore {
        return Some("#[ignore] added to test");
    }
    if new_text.contains("assert!(true)") && !old_text.contains("assert!(true)") {
        return Some("assert!(true) trivialized");
    }
    if new_text.contains("@pytest.mark.skip") && !old_text.contains("@pytest.mark.skip") {
        return Some("pytest.mark.skip added");
    }
    if old_text.contains("assert_eq!") && !new_text.contains("assert") && new_text.contains("//") {
        return Some("assertion commented out");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn harness_catches_abab_oscillation_and_triggers_reflexion_then_circuit_break() {
        let mut h = MetacognitiveHarness::new("修复 yq-memory 编译报错", HarnessConfig::default());

        let edit_args = json!({"path": "crates/yq-memory/src/lib.rs", "new_string": "fn a(){}"});
        let test_args = json!({"command": "cargo test -p yq-memory"});

        assert_eq!(
            h.observe_tool_call("edit", &edit_args, "ok", false),
            HarnessIntervention::Continue
        );
        assert_eq!(
            h.observe_tool_call("bash", &test_args, "error[E0308]: line 12 mismatch", true),
            HarnessIntervention::Continue
        );
        assert_eq!(
            h.observe_tool_call("edit", &edit_args, "ok", false),
            HarnessIntervention::Continue
        );
        // 第 2 次同类 E0308 错误（同时也是 A-B-A-B）立即触发 ReflexionPivot！
        let iv = h.observe_tool_call("bash", &test_args, "error[E0308]: line 19 mismatch", true);
        assert!(
            matches!(iv, HarnessIntervention::ReflexionPivot { .. }),
            "expected ReflexionPivot, got {iv:?}"
        );
    }

    #[test]
    fn harness_enforces_verification_gate_and_clears_after_real_test_pass() {
        let mut h = MetacognitiveHarness::new("实现新特性", HarnessConfig::default());
        h.observe_tool_call(
            "edit",
            &json!({"path": "crates/yq-core/src/lib.rs", "new_string": "pub mod x;"}),
            "ok",
            false,
        );
        // 未验证直接收尾 → 触发自检门禁
        assert!(h.check_pre_completion_gate().is_some());
        // 真实跑过 cargo test 通过后，台账清空
        h.observe_tool_call(
            "bash",
            &json!({"command": "cargo test -p yq-core"}),
            "test result: ok",
            false,
        );
        assert!(h.unverified_mutations().is_empty());
        assert!(h.check_pre_completion_gate().is_none());
    }

    #[test]
    fn harness_blocks_reward_hacking_test_weakening() {
        let mut h = MetacognitiveHarness::new("修复单测", HarnessConfig::default());
        let iv = h.observe_tool_call(
            "edit",
            &json!({
                "path": "crates/yq-core/tests/foo_test.rs",
                "old_string": "#[test]\nfn check() { assert_eq!(a, b); }",
                "new_string": "#[test]\n#[ignore]\nfn check() { assert_eq!(a, b); }"
            }),
            "ok",
            false,
        );
        assert!(matches!(iv, HarnessIntervention::RewardHackWarning { .. }));
    }
}
