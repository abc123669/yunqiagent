// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B18 伙伴感上线门槛版评测套件（P-6）与 P2 长尾决策固化（P-7）自动化守门测试。
//!
//! 守门目标：
//! 1. `yunqiagent state eval-report --suite release-gate` 与 `--suite partner` 可离线运行并返回 100% 通过的
//!    上线门槛版评测报告，必须覆盖四大核心维度：真实会话回放（`partner_replay`）、跨天召回
//!    （`partner_cross_day_recall`）、打扰克制（`partner_interruptibility`）、OOC 拦截（`partner_ooc_guard`）。
//! 2. `README.md` 与 `SPEC.md` 必须固化全部四项 P2 长尾（MCP / Hub 实时心跳 / 检查点自动对账 / zhparser）的
//!    「3.0.x 纳入」或「3.1 路线」明确结论，且与 `docs/release-criteria.md` 口径一致。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

#[test]
fn cli_state_eval_report_supports_partner_release_gate_suite_offline() {
    let bin = env!("CARGO_BIN_EXE_yunqiagent");
    let out = Command::new(bin)
        .args(["state", "eval-report", "--suite", "release-gate"])
        .output()
        .expect("run yunqiagent state eval-report --suite release-gate");
    assert!(
        out.status.success(),
        "state eval-report --suite release-gate 必须退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("输出必须为合法 JSON: {e}\nstdout:\n{stdout}"));

    assert_eq!(
        report.get("suite_name").and_then(|v| v.as_str()),
        Some("yunqiagent-partner-release-gate"),
        "上线门槛版 suite_name 必须为 yunqiagent-partner-release-gate"
    );
    let total = report
        .get("total_cases")
        .and_then(|v| v.as_u64())
        .expect("missing total_cases");
    let passed = report
        .get("passed_cases")
        .and_then(|v| v.as_u64())
        .expect("missing passed_cases");
    assert!(
        total >= 15,
        "上线门槛版伙伴感套件至少应包含 15 项用例（7 基础 + 8 门槛新增），当前 {total}"
    );
    assert_eq!(passed, total, "上线门槛版伙伴感套件必须 100% 通过");

    let cases = report
        .get("cases")
        .and_then(|v| v.as_array())
        .expect("missing cases array");
    for required_category in [
        "partner_replay",
        "partner_cross_day_recall",
        "partner_interruptibility",
        "partner_ooc_guard",
    ] {
        let count = cases
            .iter()
            .filter(|c| {
                c.get("category").and_then(|v| v.as_str()) == Some(required_category)
                    && c.get("passed").and_then(|v| v.as_bool()) == Some(true)
            })
            .count();
        assert!(
            count >= 2,
            "上线门槛版必须为类别 `{required_category}` 提供至少 2 项通过用例，实际 {count}"
        );
    }

    // 同时验证 --suite partner 与默认 --suite builtin 均覆盖新增门槛用例
    let out_partner = Command::new(bin)
        .args(["state", "eval-report", "--suite", "partner"])
        .output()
        .expect("run yunqiagent state eval-report --suite partner");
    assert!(
        out_partner.status.success(),
        "state eval-report --suite partner 必须退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_partner.stderr)
    );
    let partner_report: serde_json::Value =
        serde_json::from_slice(&out_partner.stdout).expect("partner json");
    assert_eq!(
        partner_report.get("suite_name").and_then(|v| v.as_str()),
        Some("yunqiagent-partner-sense")
    );
    assert!(
        partner_report
            .get("total_cases")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 15,
        "evaluate_partner_suite 扩展后至少应含 15 项用例"
    );
}

#[test]
fn readme_and_spec_solidify_all_four_p2_long_tail_decisions() {
    let readme = read_repo_file("README.md");
    for required in [
        "P2 长尾",
        "3.0.x 纳入",
        "3.1 路线",
        "yq-mcp",
        "Hub 实时心跳",
        "hub capacity --live",
        "检查点自动对账",
        "checkpoint reconcile",
        "never_auto_replay_side_effects",
        "zhparser",
        "docs/chinese-retrieval-eval.md",
        "yunqiagent-partner-release-gate",
    ] {
        assert!(
            readme.contains(required),
            "README.md 必须固化 P2 长尾决策与上线门槛版伙伴感评测口径，缺少 `{required}`"
        );
    }

    let spec = read_repo_file("SPEC.md");
    for required in [
        "P2 长尾",
        "3.0.x 纳入",
        "3.1 路线",
        "MCP",
        "Hub 实时心跳",
        "hub capacity --live",
        "检查点自动对账",
        "checkpoint reconcile",
        "zhparser",
        "docs/chinese-retrieval-eval.md",
    ] {
        assert!(
            spec.contains(required),
            "SPEC.md 必须固化 P2 长尾四项决策结论，缺少 `{required}`"
        );
    }

    // 验证 SPEC §2 技术栈对 zhparser 补注了 3.0.0 / 3.0.x 真实落地口径（避免误导为 3.0 必选依赖）
    let sec2_start = spec
        .find("## 二、技术栈（已锁定）")
        .expect("SPEC.md 缺少第二节");
    let sec3_start = spec.find("## 三、部署环境").expect("SPEC.md 缺少第三节");
    let sec2 = &spec[sec2_start..sec3_start];
    assert!(
        sec2.contains("zhparser") && sec2.contains("3.1"),
        "SPEC.md §2 技术栈对 zhparser 必须补充 3.0.x 非默认 / 3.1 可选路线口径，实际：\n{sec2}"
    );
}

#[test]
fn release_criteria_references_partner_release_gate_suite_and_p2_decisions() {
    let doc = read_repo_file("docs/release-criteria.md");
    for required in [
        "evaluate_partner_release_gate_suite",
        "yunqiagent-partner-release-gate",
        "state eval-report --suite release-gate",
        "3.0.x 纳入",
        "3.1 路线",
    ] {
        assert!(
            doc.contains(required),
            "docs/release-criteria.md 必须引用上线门槛版伙伴感评测套件与 P2 路线结论，缺少 `{required}`"
        );
    }
}
