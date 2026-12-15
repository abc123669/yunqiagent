// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 一、表里分离双轨意图路由与结果双态输出。
//!
//! 职责：
//! - 确定性分流日常闲聊（`Track::Actor`）与明确工程/系统/记忆/人格维护任务（`Track::Worker`）；
//! - 明确任务绕过沉默门控（`bypass_timing_gate = true`），保证干活必达；
//! - 区分简单口语结论与结构化产物（代码块/日志/路径/表格），避免去格式化或扮演改写损坏技术内容。

use serde::{Deserialize, Serialize};

/// 双轨路由目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Track {
    /// 表层：轻量化人设演绎与口语陪伴
    Actor,
    /// 底层：冷静、高确定性的任务执行与工具调用
    Worker,
}

/// 路由裁决结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub track: Track,
    pub reason: &'static str,
    pub bypass_timing_gate: bool,
}

/// Worker 产出形态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOutputKind {
    /// 简短结论（可交由 Actor 转口语，或加轻口语前缀）
    SimpleSummary,
    /// 结构化技术产物（含代码块、路径、报错堆栈、多行表格/输出），正文必须原样呈现
    StructuredArtifact,
}

const TASK_KEYWORDS: &[&str] = &[
    "帮我查",
    "帮我看",
    "查一下",
    "看看文件",
    "读一下",
    "改一下",
    "修复",
    "重构",
    "编译",
    "运行",
    "执行",
    "跑一下",
    "测试",
    "部署",
    "提交",
    "创建",
    "删除",
    "写入",
    "编辑",
    "检查",
    "排查",
    "调试",
    "总结",
    "检索",
    "搜索",
    "提醒我",
    "定时提醒",
    "记住",
    "忘掉",
    "修改人设",
    "换个人设",
    "人格",
    "persona",
    "cargo",
    "git ",
    "bash",
    "sql",
    "psql",
    "http://",
    "https://",
    "crates/",
    "src/",
    ".rs",
    ".py",
    ".toml",
    ".sql",
    ".md",
    "```",
];

/// 纯函数确定性路由：日常消息优先走 Actor 轨，明确任务信号直达 Worker 轨并强制唤醒。
pub fn route_input(input: &str, is_slash_command: bool) -> RouteDecision {
    let trimmed = input.trim();
    if is_slash_command || trimmed.starts_with('/') {
        return RouteDecision {
            track: Track::Worker,
            reason: "slash_command",
            bypass_timing_gate: true,
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    for kw in TASK_KEYWORDS {
        if lower.contains(kw) {
            return RouteDecision {
                track: Track::Worker,
                reason: "explicit_task_signal",
                bypass_timing_gate: true,
            };
        }
    }

    // 包含类 Unix 路径或 Windows 盘符路径也走 Worker
    if trimmed.contains(":\\") || trimmed.contains(":/") || has_path_token(trimmed) {
        return RouteDecision {
            track: Track::Worker,
            reason: "filesystem_path_reference",
            bypass_timing_gate: true,
        };
    }

    RouteDecision {
        track: Track::Actor,
        reason: "casual_dialogue",
        bypass_timing_gate: false,
    }
}

fn has_path_token(text: &str) -> bool {
    text.split_whitespace().any(|tok| {
        tok.starts_with("./")
            || tok.starts_with("../")
            || tok.starts_with("~/")
            || (tok.starts_with('/') && tok.len() > 2 && tok[1..].contains('/'))
    })
}

/// 判定 Worker 输出属于可口语转述的简单结论，还是必须原样保留的结构化技术产物。
pub fn classify_worker_output(text: &str) -> WorkerOutputKind {
    let trimmed = text.trim();
    if trimmed.contains("```")
        || trimmed.contains("error[")
        || trimmed.contains("panicked at")
        || trimmed.contains("EXIT=")
        || trimmed.contains("| --- |")
        || trimmed.lines().count() >= 8
        || trimmed.chars().count() >= 280
    {
        return WorkerOutputKind::StructuredArtifact;
    }
    WorkerOutputKind::SimpleSummary
}

/// 按双轨输出形态合成最终面向用户的文本：
/// - `SimpleSummary`：只呈现干净结果或交由表层转述；
/// - `StructuredArtifact`：简短人设开场白 + 原样技术正文，绝不损坏代码与数据。
pub fn compose_dual_track_output(
    intro: Option<&str>,
    worker_text: &str,
    kind: WorkerOutputKind,
) -> String {
    let body = worker_text.trim();
    match (kind, intro.map(str::trim).filter(|s| !s.is_empty())) {
        (WorkerOutputKind::StructuredArtifact, Some(line)) => format!("{line}\n\n{body}"),
        _ => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn casual_chat_routes_to_actor_and_tasks_bypass_timing_gate() {
        let casual = route_input("今天晚风好舒服呀，你在干嘛？", false);
        assert_eq!(casual.track, Track::Actor);
        assert!(!casual.bypass_timing_gate);

        let cmd = route_input("/status", true);
        assert_eq!(cmd.track, Track::Worker);
        assert!(cmd.bypass_timing_gate);

        let code = route_input("帮我查一下 crates/yq-core/src/lib.rs 里的导出", false);
        assert_eq!(code.track, Track::Worker);
        assert!(code.bypass_timing_gate);

        let persona = route_input("把你的人格语气改成更克制一点", false);
        assert_eq!(persona.track, Track::Worker);
        assert!(persona.bypass_timing_gate);
    }

    #[test]
    fn worker_output_classification_protects_code_and_logs() {
        assert_eq!(
            classify_worker_output("测试跑完了，全部通过。"),
            WorkerOutputKind::SimpleSummary
        );
        assert_eq!(
            classify_worker_output("结果如下：\n```rust\nfn main() {}\n```"),
            WorkerOutputKind::StructuredArtifact
        );
        let composed = compose_dual_track_output(
            Some("帮你查好了，下面是原始结果："),
            "```sh\ncargo test\n```",
            WorkerOutputKind::StructuredArtifact,
        );
        assert!(composed.starts_with("帮你查好了，下面是原始结果：\n\n```sh"));
    }
}
