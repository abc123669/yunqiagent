// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-14（检查点人工确认对账 CLI）与 GAP-17 守门集成测试。

use std::path::PathBuf;
use std::process::Command;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_yunqiagent"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yq-gap14-cli-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn checkpoint_cli_exposes_inspect_and_human_confirmed_reconcile() {
    let inspect_help = Command::new(bin_path())
        .args(["checkpoint", "inspect", "--help"])
        .output()
        .expect("execute yunqiagent checkpoint inspect --help");
    assert!(
        inspect_help.status.success(),
        "yunqiagent checkpoint inspect 子命令必须存在，stderr:\n{}",
        String::from_utf8_lossy(&inspect_help.stderr)
    );

    let reconcile_help = Command::new(bin_path())
        .args(["checkpoint", "reconcile", "--help"])
        .output()
        .expect("execute yunqiagent checkpoint reconcile --help");
    assert!(
        reconcile_help.status.success(),
        "yunqiagent checkpoint reconcile 子命令必须存在，stderr:\n{}",
        String::from_utf8_lossy(&reconcile_help.stderr)
    );
    let help_text = String::from_utf8_lossy(&reconcile_help.stdout);
    assert!(
        help_text.contains("--confirm"),
        "checkpoint reconcile 必须暴露 --confirm 人工确认开关，实际:\n{help_text}"
    );
    assert!(
        help_text.contains("--evidence"),
        "checkpoint reconcile 必须暴露 --evidence 核实证据参数，实际:\n{help_text}"
    );
    assert!(
        help_text.contains("--pending-disposition"),
        "checkpoint reconcile 必须暴露 --pending-disposition 未决工具处置参数，实际:\n{help_text}"
    );
}

#[test]
fn checkpoint_reconcile_cli_enforces_human_confirmation_and_pending_disposition() {
    let dir = scratch_dir("reconcile-flow");
    let file = dir.join("task-crash.jsonl");
    // 构造一条含 pending_tool 且末尾带一条撕裂 JSON 行的检查点文件
    let valid_line = serde_json::json!({
        "task_id": "task-crash",
        "phase": "executing",
        "occurred_at_ms": 1700000001000u64,
        "todo": ["[x] 备份配置", "[ ] 重启服务"],
        "completed_tools": [
            {"tool": "read", "arguments_preview": "{\"path\":\"/tmp/a\"}", "outcome": "ok"}
        ],
        "pending_tool": {
            "tool": "write",
            "arguments_preview": "{\"path\":\"/tmp/out.conf\"}",
            "outcome": "unknown"
        },
        "provider": "http://127.0.0.1:3000/v1:deepseek-chat",
        "output_tokens_used": 420,
        "note": "executing write"
    });
    let content = format!("{valid_line}\n{{\"task_id\":\"task-crash\",\"phase\":\"torn\n");
    std::fs::write(&file, content).unwrap();

    // 1) inspect 只读展示待核实工具与撕裂行计数，不修改文件
    let inspect = Command::new(bin_path())
        .args([
            "checkpoint",
            "inspect",
            "--dir",
            dir.to_str().unwrap(),
            "--task-id",
            "task-crash",
            "--json",
        ])
        .output()
        .expect("run inspect");
    assert!(
        inspect.status.success(),
        "inspect 应成功，stderr:\n{}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_json: serde_json::Value =
        serde_json::from_slice(&inspect.stdout).expect("inspect --json 应输出合法 JSON");
    assert_eq!(inspect_json["status"], "needs_pending_verification");
    assert_eq!(inspect_json["corrupted_lines"], 1);
    assert_eq!(inspect_json["valid_records"], 1);

    // 2) 未带 --confirm 时 fail-closed 拒绝落盘
    let dry = Command::new(bin_path())
        .args([
            "checkpoint",
            "reconcile",
            "--dir",
            dir.to_str().unwrap(),
            "--task-id",
            "task-crash",
            "--pending-disposition",
            "applied",
            "--operator",
            "ops-alice",
            "--evidence",
            "已核对 /tmp/out.conf 哈希一致",
        ])
        .output()
        .expect("run reconcile without confirm");
    assert!(
        !dry.status.success(),
        "缺少 --confirm 时 reconcile 必须 fail-closed 拒绝落盘"
    );

    // 3) 带 --confirm 且提供 disposition 与 evidence 时成功追加对账记录（并对凭据脱敏）
    let confirmed = Command::new(bin_path())
        .args([
            "checkpoint",
            "reconcile",
            "--dir",
            dir.to_str().unwrap(),
            "--task-id",
            "task-crash",
            "--pending-disposition",
            "applied",
            "--expected-ms",
            "1700000001000",
            "--operator",
            "ops-alice",
            "--evidence",
            "已核对文件，清理了 token=sk-secret12345678901234567890",
            "--confirm",
            "--json",
        ])
        .output()
        .expect("run reconcile with confirm");
    assert!(
        confirmed.status.success(),
        "合法人工确认对账必须成功，stderr:\n{}",
        String::from_utf8_lossy(&confirmed.stderr)
    );
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(
        !raw.contains("sk-secret12345678901234567890"),
        "对账落盘必须经 yq-redact 脱敏凭据"
    );
    assert!(raw.contains("\"phase\":\"reconciled\""), "{raw}");
    assert!(raw.contains("\"confirmed_by_human\":true"), "{raw}");

    // 4) 陈旧 --expected-ms 再次对账必须 fail-closed 拒绝
    let stale = Command::new(bin_path())
        .args([
            "checkpoint",
            "reconcile",
            "--dir",
            dir.to_str().unwrap(),
            "--task-id",
            "task-crash",
            "--expected-ms",
            "1700000001000",
            "--operator",
            "ops-alice",
            "--evidence",
            "stale retry",
            "--confirm",
        ])
        .output()
        .expect("run stale reconcile");
    assert!(
        !stale.status.success(),
        "陈旧 expected-ms 对账必须 fail-closed 拒绝"
    );

    // 5) 路径穿越 task-id 必须被拒绝
    let traversal = Command::new(bin_path())
        .args([
            "checkpoint",
            "inspect",
            "--dir",
            dir.to_str().unwrap(),
            "--task-id",
            "../etc/passwd",
        ])
        .output()
        .expect("run traversal inspect");
    assert!(
        !traversal.status.success(),
        "含路径穿越字符的 task_id 必须被拒绝"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
