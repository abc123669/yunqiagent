// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-13（HUB-01 实时心跳 + OpenCode/Hermes 实测清理与实验性边界 + hub_executions 约束评估）守门测试。

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read_doc(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"))
}

#[test]
fn cli_hub_capacity_exposes_live_flag_and_honest_snapshot_help() {
    let bin = env!("CARGO_BIN_EXE_yunqiagent");
    let out = Command::new(bin)
        .args(["hub", "capacity", "--help"])
        .output()
        .expect("spawn yunqiagent hub capacity --help");
    assert!(
        out.status.success(),
        "hub capacity --help failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--live"),
        "hub capacity --help 必须暴露 --live 实时探活参数，实得:\n{stdout}"
    );
    assert!(
        stdout.contains("快照") && stdout.contains("探活"),
        "hub capacity --help 必须明确区分默认静态快照与 --live 实时探活，实得:\n{stdout}"
    );
}

#[test]
fn gap13_docs_and_experimental_boundaries_are_consistent() {
    let ledger = read_doc("docs/upgrade-ledger.md");
    assert!(
        ledger.contains("hub capacity --live") && ledger.contains("心跳"),
        "docs/upgrade-ledger.md 必须记录 hub capacity --live 与后台心跳进展"
    );
    assert!(
        ledger.contains("hub_executions") && ledger.contains("concurrency_http"),
        "docs/upgrade-ledger.md 必须记录 hub_executions DB 级唯一约束评估（含 concurrency_http 并发分析）"
    );
    assert!(
        ledger.contains("OpenCode") && ledger.contains("Hermes") && ledger.contains("实验性"),
        "docs/upgrade-ledger.md 必须将未获真机验收的 OpenCode / Hermes 明确标注为实验性"
    );

    let stage3 = read_doc("docs/stage3-acceptance.md");
    assert!(
        stage3.contains("实验性") && stage3.contains("OpenCode") && stage3.contains("Hermes"),
        "docs/stage3-acceptance.md 必须明确 OpenCode / Hermes 当前为实验性适配器"
    );

    let rd = read_doc("docs/rd-status.md");
    assert!(
        rd.contains("OpenCode") && rd.contains("Hermes") && rd.contains("实验性"),
        "docs/rd-status.md 必须记录 OpenCode / Hermes 的实验性边界"
    );

    let release_notes = read_doc("packaging/RELEASE-NOTES.md");
    assert!(
        release_notes.contains("OpenCode")
            && release_notes.contains("Hermes")
            && release_notes.contains("实验性"),
        "packaging/RELEASE-NOTES.md 必须声明 OpenCode / Hermes 为实验性适配器"
    );
}
