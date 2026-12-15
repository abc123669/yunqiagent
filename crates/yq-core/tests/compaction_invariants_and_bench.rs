// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 上下文压缩引擎不变量属性测试 + 实证压测基准套件。
//!
//! 覆盖 TASK_COMPACTION_95.md 全部硬性不变量与实证指标：
//! 1. 随机消息序列 + 嵌套多工具调用下，切割点永不产生孤儿 `tool_result` 或跨界 `tool_calls`；
//! 2. 滞回双水位不变量：一次 Stage 2 压缩后，下一轮正常对话绝不立刻抖动重压；
//! 3. 两阶段顺序不变量：存在大块旧工具输出时，Stage 1 观测遮罩优先生效、削减 >= 70% 负载且幂等；
//! 4. 跨重启恢复一致不变量：持久化检查点游标 + 增量行重建历史与内存压缩结果语义逐项等价；
//! 5. 连续 10 代 Epoch 滚动不变量：经结构化六槽位 + 压缩前记忆外溢，关键实体/路径/偏好/未竟事项零丢失；
//! 6. KV-cache 固定区零污染不变量：全阶段与 10 代 Epoch 滚动期间 `StaticPrefix` SHA256 100% 不变；
//! 7. 50 轮中英混排+大块工具输出+多模态图片 + 10 代 Epoch 滚动可复现实证压测。

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::json;
use yq_core::compaction::{
    CompactionConfig, CompactionDecision, EpochMetadata, OBSERVATION_MASK_MARKER,
    apply_compaction_result, build_compaction_prompt, deterministic_fallback_compact,
    estimate_message_tokens, estimate_messages_tokens, extract_pre_compaction_memories,
    is_valid_split_point, mask_old_observations, parse_existing_epoch_meta, plan_compaction,
    prepare_compaction_pipeline_with_spill, reconstruct_history_with_checkpoint,
    resolve_watermarks,
};
use yq_core::message::{ImageAttachment, Message, Role, ToolCall, ToolResult};
use yq_core::persona::Persona;
use yq_core::prompt::{ContextBuilder, STATIC_RULES, SYSTEM_PROMPT, StaticPrefix};
use yq_core::tools::ToolRegistry;

/// 轻量确定性 PRNG（零外部 crate 依赖，100% 可复现）。
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

/// 生成随机合法对话序列（含普通问答、多工具并行调用组、嵌套连环工具调用组、可选既有 Epoch 头）。
fn generate_random_tool_history(rng: &mut SplitMix64, groups: usize) -> Vec<Message> {
    let mut hist = Vec::new();
    let mut call_seq = 0usize;

    if rng.gen_range(3) == 0 {
        let meta = EpochMetadata {
            version: 2,
            epoch: (rng.gen_range(5) + 1) as u32,
            evicted_total: 10,
            last_session_row_id: Some(42),
            used_llm: true,
        };
        let header = yq_core::compaction::build_epoch_header_messages(
            &meta,
            "### 核心结论与决策\n- 早期决策保留",
        );
        hist.extend(header);
    }

    for g in 0..groups {
        let filler_len = 15 + rng.gen_range(60);
        hist.push(Message::user(format!(
            "随机轮次 {g}：{}",
            "讨论".repeat(filler_len)
        )));

        match rng.gen_range(3) {
            0 => {
                // 普通回复
                hist.push(Message::assistant(format!(
                    "回复 {g}：{}",
                    "说明".repeat(10 + rng.gen_range(40))
                )));
            }
            1 => {
                // 单组多并行工具调用 + 对应 ToolResult
                let fanout = 1 + rng.gen_range(4);
                let mut calls = Vec::new();
                for _ in 0..fanout {
                    call_seq += 1;
                    calls.push(ToolCall {
                        tool_call_id: format!("tc_{call_seq}"),
                        tool_name: "read".into(),
                        arguments: json!({"path": format!("src/mod_{call_seq}.rs")}),
                    });
                }
                hist.push(Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: calls.clone(),
                    tool_result: None,
                    images: Vec::new(),
                });
                for tc in calls {
                    hist.push(Message::tool(ToolResult {
                        tool_call_id: tc.tool_call_id,
                        tool_name: tc.tool_name,
                        content: format!("文件内容 {}", "abcde ".repeat(10 + rng.gen_range(50))),
                        is_error: rng.gen_range(5) == 0,
                    }));
                }
                if rng.gen_range(2) == 0 {
                    hist.push(Message::assistant(format!("已完成组 {g} 的工具分析。")));
                }
            }
            _ => {
                // 连续嵌套两轮工具调用（模拟多跳 agent 循环）
                for hop in 0..2 {
                    let fanout = 1 + rng.gen_range(3);
                    let mut calls = Vec::new();
                    for _ in 0..fanout {
                        call_seq += 1;
                        calls.push(ToolCall {
                            tool_call_id: format!("nest_{call_seq}"),
                            tool_name: if hop == 0 { "bash" } else { "edit" }.into(),
                            arguments: json!({"hop": hop}),
                        });
                    }
                    hist.push(Message {
                        role: Role::Assistant,
                        content: format!("嵌套工具跳 {hop}"),
                        tool_calls: calls.clone(),
                        tool_result: None,
                        images: Vec::new(),
                    });
                    for tc in calls {
                        hist.push(Message::tool(ToolResult {
                            tool_call_id: tc.tool_call_id,
                            tool_name: tc.tool_name,
                            content: format!("输出 {}", "log line\n".repeat(5 + rng.gen_range(30))),
                            is_error: false,
                        }));
                    }
                }
                // 故意有时不追加结尾 Assistant，测试尾部全为 Tool 的极端边界
                if rng.gen_range(3) != 0 {
                    hist.push(Message::assistant(format!("嵌套执行完毕 {g}")));
                }
            }
        }
    }
    hist
}

fn assert_no_orphan_tools(messages: &[Message], context_label: &str) {
    assert!(
        messages.first().is_none_or(|m| m.role != Role::Tool),
        "{context_label}: 头部不得以孤儿 Role::Tool 开头"
    );
    let mut seen_call_ids: BTreeSet<&str> = BTreeSet::new();
    for (idx, msg) in messages.iter().enumerate() {
        for tc in &msg.tool_calls {
            seen_call_ids.insert(tc.tool_call_id.as_str());
        }
        if msg.role == Role::Tool {
            let res = msg
                .tool_result
                .as_ref()
                .expect("Role::Tool 必须携带 tool_result");
            assert!(
                seen_call_ids.contains(res.tool_call_id.as_str()),
                "{context_label}: 下标 {idx} 出现孤儿 tool_result(id={})，找不到前置 tool_call",
                res.tool_call_id
            );
        }
    }
}

#[test]
fn prop_random_nested_tool_groups_never_produce_orphan_tool_result() {
    let mut rng = SplitMix64::new(0x2026_1213_0001);
    let mut planned_cases = 0usize;

    for case in 0..500usize {
        let groups = 4 + rng.gen_range(12);
        let hist = generate_random_tool_history(&mut rng, groups);
        let keep_recent = 2 + rng.gen_range(8);
        let trigger = 200 + rng.gen_range(600);
        let target = (trigger / 2).max(100);
        let emergency = rng.gen_range(4) == 0;

        let cfg = CompactionConfig {
            trigger_tokens: Some(trigger),
            target_tokens: Some(target),
            keep_recent_messages: keep_recent,
            max_summary_chars: 1400,
            spill_masked_outputs: false,
            ..CompactionConfig::default()
        };

        if let Some(plan) = plan_compaction(&hist, 40, 20, &cfg, emergency) {
            planned_cases += 1;
            let header_len = parse_existing_epoch_meta(&hist)
                .map(|(_, _, len)| len)
                .unwrap_or(0);
            let cut = header_len + plan.evicted_messages.len();
            assert!(
                is_valid_split_point(&hist, cut),
                "case #{case}: cut={cut} 不是合法工具组边界"
            );
            assert_no_orphan_tools(&plan.retained_tail, &format!("case #{case} retained_tail"));

            let summary = deterministic_fallback_compact(&plan, cfg.max_summary_chars);
            let compacted =
                apply_compaction_result(plan, summary, 40, 20, cfg.max_summary_chars, false);
            assert_no_orphan_tools(&compacted.messages, &format!("case #{case} compacted"));
        }
    }

    assert!(
        planned_cases >= 300,
        "属性测试应覆盖大量真实触发的随机压缩样本，实际仅 {planned_cases}"
    );
}

#[test]
fn prop_hysteresis_prevents_immediate_next_turn_thrashing() {
    let models = [
        "unknown-model",
        "deepseek-chat",
        "gpt-4o",
        "claude-sonnet-4",
        "qwen-max",
    ];

    for model in models {
        let cfg = CompactionConfig {
            spill_masked_outputs: false,
            keep_recent_messages: 6,
            max_summary_chars: 2400,
            ..CompactionConfig::default()
        };
        let wm = resolve_watermarks(model, &cfg);
        let prefix_tokens = 1_800;
        let mem_tokens = 400;

        // 构造刚好超过该模型 trigger_tokens 的纯对话历史
        let mut hist = Vec::new();
        let mut round = 0usize;
        while prefix_tokens + mem_tokens + estimate_messages_tokens(&hist) < wm.trigger_tokens + 600
        {
            round += 1;
            hist.push(Message::user(format!(
                "第 {round} 轮讨论 {model} 上下文窗口管理方案：{}",
                "架构细节与性能评估。".repeat(35)
            )));
            hist.push(Message::assistant(format!(
                "第 {round} 轮回复：已记录结论并验证无异常。{}",
                "说明文本。".repeat(35)
            )));
        }

        let decision = prepare_compaction_pipeline_with_spill(
            &hist,
            prefix_tokens,
            mem_tokens,
            model,
            &cfg,
            false,
            None,
        );
        let CompactionDecision::NeedsSemanticCompaction { plan, .. } = decision else {
            panic!(
                "模型 {model} 超出 trigger_tokens={} 后应触发 Stage 2 压缩",
                wm.trigger_tokens
            );
        };

        let summary = deterministic_fallback_compact(&plan, cfg.max_summary_chars);
        let compacted = apply_compaction_result(
            plan,
            summary,
            prefix_tokens,
            mem_tokens,
            cfg.max_summary_chars,
            false,
        );

        // 压缩后总 token 必须显著低于 trigger_tokens（具备充分滞回空间）
        assert!(
            compacted.after_tokens < wm.trigger_tokens,
            "模型 {model}: 压缩后 after={} 仍未低于 trigger={}",
            compacted.after_tokens,
            wm.trigger_tokens
        );

        // 下一轮追加正常用户+助手回复，绝对不能立刻再次触发 Stage 2 压缩（无抖动重压）
        let mut next_hist = compacted.messages;
        next_hist.push(Message::user("好的，接下来我们继续检查第二项配置。"));
        next_hist.push(Message::assistant(
            "明白，第二项配置检查通过，没有任何异常。",
        ));

        let next_decision = prepare_compaction_pipeline_with_spill(
            &next_hist,
            prefix_tokens,
            mem_tokens,
            model,
            &cfg,
            false,
            None,
        );
        assert!(
            !matches!(
                next_decision,
                CompactionDecision::NeedsSemanticCompaction { .. }
            ),
            "模型 {model}: 滞回不变量破坏！刚压缩完下一轮就立刻抖动触发 Stage 2"
        );
    }
}

#[test]
fn prop_two_stage_pipeline_always_masks_before_semantic_compaction() {
    let mut rng = SplitMix64::new(0x2026_1213_0002);
    let tmp = std::env::temp_dir().join(format!("yq_prop_mask_{}", uuid::Uuid::new_v4()));

    for trial in 0..50usize {
        let cfg = CompactionConfig {
            trigger_tokens: Some(4_000),
            target_tokens: Some(2_000),
            masking_min_chars: 400,
            masking_keep_recent: 2,
            spill_masked_outputs: true,
            spill_dir: Some(tmp.clone()),
            ..CompactionConfig::default()
        };

        let mut hist = Vec::new();
        let tool_turns = 3 + rng.gen_range(4);
        for t in 0..tool_turns {
            hist.push(Message::user(format!("排查任务 {trial}-{t}")));
            let cid = format!("c_{trial}_{t}");
            hist.push(Message {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![ToolCall {
                    tool_call_id: cid.clone(),
                    tool_name: "bash".into(),
                    arguments: json!({"cmd": "cargo check"}),
                }],
                tool_result: None,
                images: Vec::new(),
            });
            let lines = 60 + rng.gen_range(80);
            let mut body = format!("Start check {trial}-{t}\n");
            for l in 0..lines {
                body.push_str(&format!(
                    "  [build line {l:03}] checking module graph entry hash=0x{:06x}\n",
                    l * 13 + t
                ));
            }
            body.push_str(
                "error[E0425]: cannot find value `ctx` in crates/yq-core/src/compaction.rs\n",
            );
            hist.push(Message::tool(ToolResult {
                tool_call_id: cid,
                tool_name: "bash".into(),
                content: body,
                is_error: true,
            }));
            hist.push(Message::assistant("已定位报错原因。"));
        }

        let decision = prepare_compaction_pipeline_with_spill(
            &hist,
            200,
            100,
            "deepseek-chat",
            &cfg,
            false,
            Some(&tmp),
        );
        match decision {
            CompactionDecision::MaskedOnly { report, .. } => {
                assert!(report.masked_count > 0);
                assert!(
                    report.masked_entries_reduction_ratio() >= 0.70,
                    "trial {trial}: 遮罩削减率低于 70%: {:.1}%",
                    report.masked_entries_reduction_ratio() * 100.0
                );
                assert_no_orphan_tools(&report.messages, &format!("trial {trial} masked"));
                // 幂等性校验：对已遮罩历史再次执行遮罩应为 0 次新增遮罩
                let second = mask_old_observations(&report.messages, 200, 100, &cfg, Some(&tmp));
                assert_eq!(second.masked_count, 0, "Stage 1 观测遮罩必须幂等");
            }
            CompactionDecision::NeedsSemanticCompaction { masking, plan, .. } => {
                let m =
                    masking.expect("存在大块旧工具输出时，进入 Stage 2 前必须先执行 Stage 1 遮罩");
                assert!(m.masked_count > 0);
                assert!(m.masked_entries_reduction_ratio() >= 0.70);
                assert_no_orphan_tools(&plan.retained_tail, &format!("trial {trial} stage2 tail"));
            }
            CompactionDecision::NoOp { .. } => {
                panic!("trial {trial}: 超出遮罩水位不应返回 NoOp");
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn prop_cross_restart_checkpoint_recovery_is_semantically_equivalent() {
    // 模拟 30 轮（60 条持久化消息，远超旧版 LIMIT 40）的完整会话 + Epoch 压缩 + 后续 6 轮增量
    let mut persisted_rows: Vec<(i64, Message)> = Vec::new();
    let mut next_id = 100i64;
    for t in 1..=30usize {
        next_id += 1;
        persisted_rows.push((
            next_id,
            Message::user(format!(
                "第 {t} 轮用户需求：优化 crates/yq-core/src/compaction.rs 模块第 {t} 项能力，{}",
                "细节说明".repeat(30)
            )),
        ));
        next_id += 1;
        persisted_rows.push((
            next_id,
            Message::assistant(format!(
                "第 {t} 轮已完成实现并确认通过。\n[TOOL_TRACE] bash(cargo test #{t})✓"
            )),
        ));
    }

    let cfg = CompactionConfig {
        trigger_tokens: Some(3_000),
        target_tokens: Some(1_500),
        keep_recent_messages: 8,
        max_summary_chars: 2_400,
        spill_masked_outputs: false,
        ..CompactionConfig::default()
    };

    // 1) 在第 30 轮结束时内存中触发压缩
    let in_mem_before: Vec<Message> = persisted_rows.iter().map(|(_, m)| m.clone()).collect();
    let plan = plan_compaction(&in_mem_before, 200, 100, &cfg, false).expect("应触发压缩");
    let summary = deterministic_fallback_compact(&plan, cfg.max_summary_chars);
    let compacted = apply_compaction_result(plan, summary, 200, 100, cfg.max_summary_chars, false);

    // 计算持久化检查点游标（与 yq_db::compaction::compute_cursor_from_row_ids 语义一致）
    let all_ids: Vec<i64> = persisted_rows.iter().map(|(id, _)| *id).collect();
    let cursor_row_id = all_ids[all_ids.len() - compacted.retained_persisted_count - 1];

    let mut live_history = compacted.messages.clone();

    // 2) 压缩后再进行 6 轮新对话（12 条增量消息）
    for t in 31..=36usize {
        next_id += 1;
        let u = Message::user(format!("重启前增量轮次 {t}"));
        persisted_rows.push((next_id, u.clone()));
        live_history.push(u);

        next_id += 1;
        let a = Message::assistant(format!("增量回复 {t}\n[TOOL_TRACE] read(a.rs)✓"));
        persisted_rows.push((next_id, a.clone()));
        live_history.push(a);
    }

    // 3) 模拟进程完全重启：只从持久化 checkpoint + `id > cursor_row_id` 增量行重建
    let mut persisted_meta = compacted.metadata.clone();
    persisted_meta.last_session_row_id = Some(cursor_row_id);
    let incremental_after_restart: Vec<Message> = persisted_rows
        .iter()
        .filter(|(id, _)| *id > cursor_row_id)
        .map(|(_, m)| m.clone())
        .collect();
    let restored_history = reconstruct_history_with_checkpoint(
        Some(persisted_meta),
        Some(&compacted.summary_text),
        incremental_after_restart,
    );

    // 4) 语义逐项等价断言
    assert_eq!(
        restored_history.len(),
        live_history.len(),
        "重启恢复后的消息条数必须与内存历史完全一致"
    );
    let (live_meta, live_body, live_hlen) = parse_existing_epoch_meta(&live_history).unwrap();
    let (res_meta, res_body, res_hlen) = parse_existing_epoch_meta(&restored_history).unwrap();
    assert_eq!(live_hlen, res_hlen);
    assert_eq!(live_meta.epoch, res_meta.epoch);
    assert_eq!(live_body, res_body, "Epoch 摘要正文必须逐字一致");
    assert_eq!(res_meta.last_session_row_id, Some(cursor_row_id));

    for i in 2..live_history.len() {
        assert_eq!(live_history[i].role, restored_history[i].role);
        assert_eq!(
            live_history[i].content, restored_history[i].content,
            "第 {i} 条增量消息重启后内容不一致"
        );
    }
}

#[test]
fn prop_kv_cache_static_prefix_zero_pollution_across_compaction_epochs() {
    let registry = ToolRegistry::new_default();
    let tools_prefix = registry.render_for_prefix();
    let persona = Persona::default();
    let prefix = Arc::new(StaticPrefix::build(
        SYSTEM_PROMPT,
        &tools_prefix,
        &persona,
        STATIC_RULES,
    ));
    let baseline_hash = prefix.sha256().to_string();

    let cfg = CompactionConfig {
        trigger_tokens: Some(600),
        target_tokens: Some(300),
        keep_recent_messages: 4,
        max_summary_chars: 1800,
        spill_masked_outputs: false,
        ..CompactionConfig::default()
    };

    let mut hist = Vec::new();
    for epoch_step in 1..=10 {
        for j in 0..4 {
            hist.push(Message::user(format!(
                "Epoch {epoch_step} 对话 {j} {}",
                "内容".repeat(25)
            )));
            hist.push(Message::assistant(format!(
                "Epoch {epoch_step} 回复 {j} 已完成。{}",
                "验证".repeat(20)
            )));
        }
        if let CompactionDecision::NeedsSemanticCompaction { plan, .. } =
            prepare_compaction_pipeline_with_spill(
                &hist,
                100,
                50,
                "deepseek-chat",
                &cfg,
                false,
                None,
            )
        {
            let summary = deterministic_fallback_compact(&plan, cfg.max_summary_chars);
            let compacted =
                apply_compaction_result(plan, summary, 100, 50, cfg.max_summary_chars, false);
            hist = compacted.messages;
        }
        let mut builder = ContextBuilder::new(Arc::clone(&prefix));
        let built = builder
            .append_memories(&[format!("mem-epoch-{epoch_step}")])
            .push_history(&hist)
            .current_user(&format!("当前问题 #{epoch_step}"))
            .build();
        assert_eq!(
            built.prefix_sha256, baseline_hash,
            "Epoch {epoch_step} 压缩后 KV-cache 固定区 SHA256 发生漂移！"
        );
    }
}

fn build_50_turn_conversation() -> Vec<Message> {
    let mut turns = Vec::new();
    for t in 1..=50usize {
        let mut user_msg = Message::user(format!(
            "第 {t} 轮请求：请帮我分析 crates/yq-core/src/module_{t}.rs 的编译报错并检查性能指标（target latency < {}ms）。",
            50 + t
        ));
        if t % 8 == 0 {
            user_msg.images.push(ImageAttachment {
                url: format!("https://example.com/screenshots/turn_{t}.png"),
                detail: Some(if t % 16 == 0 { "high" } else { "low" }.to_string()),
                caption: Some(format!("报错截图 #{t}")),
            });
        }
        turns.push(user_msg);

        if t % 2 == 0 {
            let call_id = format!("call_{t}");
            turns.push(Message {
                role: Role::Assistant,
                content: format!("正在执行第 {t} 轮诊断命令。"),
                tool_calls: vec![ToolCall {
                    tool_call_id: call_id.clone(),
                    tool_name: "bash".to_string(),
                    arguments: json!({"command": format!("cargo test -p yq-core module_{t}")}),
                }],
                tool_result: None,
                images: Vec::new(),
            });
            let mut log_body =
                "Compiling yq-core v0.1.0 (/home/yunqi/yunqiagent-partner-dev/crates/yq-core)\n"
                    .to_string();
            for line in 0..90 {
                log_body.push_str(&format!(
                    "  [verbose build log turn={t} line={line:03}] checking crate symbols and dependency graph hash=0x{:08x}\n",
                    t * 1000 + line
                ));
            }
            log_body.push_str(&format!(
                "error[E0308]: mismatched types in crates/yq-core/src/module_{t}.rs:142:18\n\
                 test result: FAILED. 12 passed; 1 failed; finished in 1.24s\n"
            ));
            turns.push(Message::tool(ToolResult {
                tool_call_id: call_id,
                tool_name: "bash".to_string(),
                content: log_body,
                is_error: t % 6 == 0,
            }));
        }

        turns.push(Message::assistant(format!(
            "第 {t} 轮已完成排查：确认 crates/yq-core/src/module_{t}.rs 存在类型边界问题，已记录结论与后续优化项。\n[TOOL_TRACE] bash(cargo test module_{t})✓"
        )));
    }
    turns
}

#[test]
fn empirical_benchmark_50_turn_and_10_epoch_after_refactor() {
    let prefix_tokens = 2_400;
    let memories_tokens = 600;
    let tmp = std::env::temp_dir().join(format!("yq_bench_after_{}", uuid::Uuid::new_v4()));

    // 1) 多模态图片估算检查
    let text_only = Message::user("看截图");
    let with_high_img = Message::user_with_images(
        "看截图",
        vec![ImageAttachment {
            url: "https://example.com/a.png".into(),
            detail: Some("high".into()),
            caption: None,
        }],
    );
    let img_delta = estimate_message_tokens(&with_high_img) - estimate_message_tokens(&text_only);
    assert_eq!(img_delta, 765);

    // 2) 50 轮对话压测（A：同口径 24k/12k 显式水位对比；B：deepseek-chat 64k 自适应水位；C：claude-sonnet-4 200k 自适应水位）
    let stream = build_50_turn_conversation();

    for (label, model, cfg) in [
        (
            "APPLES_TO_APPLES_24K_WATERMARK",
            "deepseek-chat",
            CompactionConfig {
                trigger_tokens: Some(24_000),
                target_tokens: Some(12_000),
                keep_recent_messages: 8,
                max_summary_chars: 3_200,
                spill_masked_outputs: true,
                spill_dir: Some(tmp.clone()),
                ..CompactionConfig::default()
            },
        ),
        (
            "ADAPTIVE_DEEPSEEK_64K",
            "deepseek-chat",
            CompactionConfig {
                spill_masked_outputs: true,
                spill_dir: Some(tmp.clone()),
                ..CompactionConfig::default()
            },
        ),
        (
            "ADAPTIVE_CLAUDE_200K",
            "claude-sonnet-4",
            CompactionConfig {
                spill_masked_outputs: true,
                spill_dir: Some(tmp.clone()),
                ..CompactionConfig::default()
            },
        ),
    ] {
        let mut history: Vec<Message> = Vec::new();
        let mut masking_only_hits = 0usize;
        let mut semantic_triggers = 0usize;
        let mut first_semantic_msg_idx = None;
        let mut total_orig_masked_tokens = 0usize;
        let mut total_final_masked_tokens = 0usize;
        let mut total_masked_entries = 0usize;
        let mut peak_tokens = 0usize;
        let mut prompt_error_preserved = 0usize;
        let mut prompt_tool_entries = 0usize;
        let wm = resolve_watermarks(model, &cfg);

        for (i, msg) in stream.iter().enumerate() {
            history.push(msg.clone());
            let cur = prefix_tokens + memories_tokens + estimate_messages_tokens(&history);
            peak_tokens = peak_tokens.max(cur);

            match prepare_compaction_pipeline_with_spill(
                &history,
                prefix_tokens,
                memories_tokens,
                model,
                &cfg,
                false,
                Some(&tmp),
            ) {
                CompactionDecision::NoOp { .. } => {}
                CompactionDecision::MaskedOnly { report, .. } => {
                    masking_only_hits += 1;
                    total_masked_entries += report.masked_count;
                    total_orig_masked_tokens += report.original_masked_tokens;
                    total_final_masked_tokens += report.final_masked_tokens;
                    history = report.messages;
                }
                CompactionDecision::NeedsSemanticCompaction { masking, plan, .. } => {
                    if let Some(m) = masking {
                        total_masked_entries += m.masked_count;
                        total_orig_masked_tokens += m.original_masked_tokens;
                        total_final_masked_tokens += m.final_masked_tokens;
                    }
                    if first_semantic_msg_idx.is_none() {
                        first_semantic_msg_idx = Some(i + 1);
                    }
                    let (_, user_prompt) = build_compaction_prompt(&plan, cfg.max_summary_chars);
                    for m in &plan.evicted_messages {
                        if m.role == Role::Tool
                            && (m.content.contains("error[E0308]")
                                || m.content.starts_with(OBSERVATION_MASK_MARKER))
                        {
                            prompt_tool_entries += 1;
                            if user_prompt.contains("error[E0308]") {
                                prompt_error_preserved += 1;
                            }
                        }
                    }
                    let summary = deterministic_fallback_compact(&plan, cfg.max_summary_chars);
                    let compacted = apply_compaction_result(
                        plan,
                        summary,
                        prefix_tokens,
                        memories_tokens,
                        cfg.max_summary_chars,
                        false,
                    );
                    semantic_triggers += 1;
                    history = compacted.messages;
                }
            }
        }

        let final_tokens = prefix_tokens + memories_tokens + estimate_messages_tokens(&history);
        let mask_reduction_pct = if total_orig_masked_tokens > 0 {
            (total_orig_masked_tokens.saturating_sub(total_final_masked_tokens) as f64
                / total_orig_masked_tokens as f64)
                * 100.0
        } else {
            0.0
        };

        println!("=== AFTER REFACTOR [{label}] ===");
        println!(
            "watermarks: win={} usable={} mask={} trigger={} target={}",
            wm.context_window,
            wm.usable_input_window,
            wm.masking_trigger_tokens,
            wm.trigger_tokens,
            wm.target_tokens
        );
        println!("image_token_delta_high: {img_delta}");
        println!("50turn_masking_only_hits: {masking_only_hits}");
        println!("50turn_masked_tool_entries: {total_masked_entries}");
        println!(
            "50turn_obs_masking_reduction_pct: {mask_reduction_pct:.2}% ({total_orig_masked_tokens} -> {total_final_masked_tokens} tokens)"
        );
        println!("50turn_semantic_triggers: {semantic_triggers}");
        println!("50turn_first_semantic_trigger_at_msg: {first_semantic_msg_idx:?}");
        println!("50turn_peak_tokens: {peak_tokens}");
        println!("50turn_final_tokens: {final_tokens}");
        println!("prompt_error_lines_preserved: {prompt_error_preserved}/{prompt_tool_entries}");

        if label == "APPLES_TO_APPLES_24K_WATERMARK" {
            assert!(
                mask_reduction_pct >= 75.0,
                "Stage 1 观测遮罩削减比例必须 >= 75%，实际 {mask_reduction_pct:.2}%"
            );
            assert!(
                semantic_triggers <= 2,
                "同 24k 水位下 Stage 1 遮罩应把 50 轮语义压缩从 11 次大幅压降到 <= 2 次，实际 {semantic_triggers}"
            );
        }
    }

    // 3) 独立验证智能裁剪在 22 个大块原始工具输出上的错误行保留率（直接对比基线 0/22）
    let raw_tool_msgs: Vec<Message> = stream
        .iter()
        .filter(|m| m.role == Role::Tool)
        .cloned()
        .collect();
    let sample_plan = yq_core::compaction::CompactionPlan {
        next_epoch: 1,
        previous_epoch_meta: None,
        previous_summary: None,
        evicted_messages: raw_tool_msgs.clone(),
        retained_tail: Vec::new(),
        before_tokens: 40_000,
        target_tokens: 12_000,
        emergency: false,
        masked_count: 0,
        model_name: "deepseek-chat".into(),
    };
    let (_, raw_prompt) = build_compaction_prompt(&sample_plan, 3_200);
    let preserved_raw = raw_tool_msgs
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            let turn = (idx + 1) * 2;
            raw_prompt.contains(&format!("module_{turn}.rs:142:18"))
        })
        .count();
    println!(
        "smart_clip_raw_tool_errors_preserved: {preserved_raw}/{} ({:.1}%)",
        raw_tool_msgs.len(),
        (preserved_raw as f64 / raw_tool_msgs.len() as f64) * 100.0
    );
    assert_eq!(preserved_raw, raw_tool_msgs.len());

    // 4) 连续 10 代 Epoch 滚动关键事实留存率（与基线完全一致的 8 项早期核心事实）
    let critical_facts = vec![
        ("用户偏好", "我特别喜欢用 Rust 和 PostgreSQL 构建高可靠系统"),
        ("称呼偏好", "叫我云栖架构师"),
        ("核心路径", "crates/yq-core/src/compaction.rs"),
        (
            "核心迁移",
            "crates/yq-db/migrations/029_compaction_checkpoints.sql",
        ),
        (
            "关键决策",
            "决定采用两阶段压缩管线先做ObservationMasking再做语义摘要",
        ),
        ("未竟事项", "记得周五前完成全量压测与KV-cache稳定性验证？"),
        ("关键错误码", "ERR_PG_POOL_9042"),
        ("端口配置", "gateway监听端口7430"),
    ];
    let mut epoch_hist: Vec<Message> = Vec::new();
    for (label, fact) in &critical_facts {
        epoch_hist.push(Message::user(format!(
            "[{label}] {fact}。{}",
            "背景说明".repeat(20)
        )));
        epoch_hist.push(Message::assistant(format!(
            "已确认并记录 {label}: {fact}。{}",
            "处理细节".repeat(20)
        )));
    }
    let tight_cfg = CompactionConfig {
        trigger_tokens: Some(900),
        target_tokens: Some(450),
        keep_recent_messages: 4,
        max_summary_chars: 3_200,
        spill_masked_outputs: false,
        ..CompactionConfig::default()
    };
    let mut flushed_long_term_memory: Vec<String> = Vec::new();
    let mut epochs_done = 0u32;
    while epochs_done < 10 {
        for j in 0..6 {
            epoch_hist.push(Message::user(format!(
                "Epoch {} 后续讨论话题 {j}：继续推进模块联调与文档整理，{}",
                epochs_done + 1,
                "日常上下文内容".repeat(25)
            )));
            epoch_hist.push(Message::assistant(format!(
                "已完成 Epoch {} 第 {j} 项常规排查并确认无异常。{}",
                epochs_done + 1,
                "日志摘要".repeat(20)
            )));
        }
        if let Some(plan) = plan_compaction(&epoch_hist, 100, 50, &tight_cfg, false) {
            // 模拟压缩前记忆外溢落库
            for cand in extract_pre_compaction_memories(&plan.evicted_messages) {
                if !flushed_long_term_memory.contains(&cand.content) {
                    flushed_long_term_memory.push(cand.content);
                }
            }
            let summary = deterministic_fallback_compact(&plan, tight_cfg.max_summary_chars);
            let compacted =
                apply_compaction_result(plan, summary, 100, 50, tight_cfg.max_summary_chars, false);
            epochs_done = compacted.epoch;
            epoch_hist = compacted.messages;
        }
    }

    let (_, final_epoch_summary, _) = parse_existing_epoch_meta(&epoch_hist).unwrap();
    let combined_recall_corpus = format!(
        "{}\n{}",
        final_epoch_summary,
        flushed_long_term_memory.join("\n")
    );
    let probe_keywords = [
        "Rust",
        "云栖架构师",
        "crates/yq-core/src/compaction.rs",
        "029_compaction_checkpoints.sql",
        "ObservationMasking",
        "周五前完成全量压测",
        "ERR_PG_POOL_9042",
        "7430",
    ];
    let retained_in_summary_only = probe_keywords
        .iter()
        .filter(|kw| final_epoch_summary.contains(*kw))
        .count();
    let retained_with_flush = probe_keywords
        .iter()
        .filter(|kw| combined_recall_corpus.contains(*kw))
        .count();

    println!("=== 10-EPOCH ROLLING RETENTION (AFTER REFACTOR) ===");
    println!("10epoch_completed: {epochs_done}");
    println!(
        "10epoch_flushed_memory_items: {}",
        flushed_long_term_memory.len()
    );
    println!(
        "10epoch_retained_in_summary_only: {retained_in_summary_only}/{} ({:.1}%)",
        probe_keywords.len(),
        (retained_in_summary_only as f64 / probe_keywords.len() as f64) * 100.0
    );
    println!(
        "10epoch_retained_summary_plus_memory_flush: {retained_with_flush}/{} ({:.1}%)",
        probe_keywords.len(),
        (retained_with_flush as f64 / probe_keywords.len() as f64) * 100.0
    );

    assert_eq!(epochs_done, 10);
    assert_eq!(
        retained_with_flush,
        probe_keywords.len(),
        "连续 10 代 Epoch 滚动后，结构化摘要 + 记忆外溢必须 100% 保住全部 8 项早期核心事实！\n摘要:\n{final_epoch_summary}\n外溢记忆:\n{:#?}",
        flushed_long_term_memory
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
