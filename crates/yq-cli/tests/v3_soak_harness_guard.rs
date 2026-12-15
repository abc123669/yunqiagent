// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B14 产品化·真实长跑浸泡（P-3）脚本与文档边界自动化守门测试。
//!
//! 守门目标：
//! 1. `scripts/stage3_soak_runner.py` 存在、暴露完整采样/网关伴随/报告参数，且离线 `--self-test` 通过。
//! 2. `scripts/stage2_network_smoke.py` 保持原有单轮参数向后兼容，新增 `--rounds` / `--duration-seconds` /
//!    `--pause-between-rounds` / `--report-out` / `--keep-db` / `--self-test` 长跑重复能力且 `--self-test` 通过。
//! 3. `crates/yq-life/tests/stage3_soak.rs` 持续强制回环隔离库（`127.0.0.1` + `yq_test`）、合法时长区间与 `model_calls == 0`。
//! 4. `docs/soak-acceptance.md` 与 `docs/release-criteria.md` 记录 B14 长跑入口与诚实边界，不伪装未达标时长。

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
fn stage3_soak_runner_exists_and_passes_self_test() {
    let script = repo_root().join("scripts/stage3_soak_runner.py");
    assert!(
        script.is_file(),
        "stage3 长跑采样脚本必须存在: {}",
        script.display()
    );

    let help = Command::new("python3")
        .arg(&script)
        .arg("--help")
        .output()
        .expect("run stage3_soak_runner.py --help");
    assert!(
        help.status.success(),
        "stage3_soak_runner.py --help 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--soak-bin",
        "--duration-seconds",
        "--interval-seconds",
        "--gateway-bin",
        "--report-out",
        "--self-test",
    ] {
        assert!(
            help_text.contains(flag),
            "stage3_soak_runner.py --help 缺少必需参数 `{flag}`，实际输出:\n{help_text}"
        );
    }

    let self_test = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("run stage3_soak_runner.py --self-test");
    assert!(
        self_test.status.success(),
        "stage3_soak_runner.py --self-test 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&self_test.stderr)
    );
    let stdout = String::from_utf8_lossy(&self_test.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--self-test 必须输出合法 JSON: {e}\n原始输出:\n{stdout}"));
    assert_eq!(parsed["self_test"], "passed");
}

#[test]
fn stage2_network_smoke_supports_repeatable_soak_and_passes_self_test() {
    let script = repo_root().join("scripts/stage2_network_smoke.py");
    assert!(script.is_file());

    let help = Command::new("python3")
        .arg(&script)
        .arg("--help")
        .output()
        .expect("run stage2_network_smoke.py --help");
    assert!(
        help.status.success(),
        "stage2_network_smoke.py --help 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--master",
        "--worker",
        "--psql",
        "--live-claude",
        "--rounds",
        "--duration-seconds",
        "--pause-between-rounds",
        "--report-out",
        "--keep-db",
        "--self-test",
    ] {
        assert!(
            help_text.contains(flag),
            "stage2_network_smoke.py --help 缺少参数 `{flag}`，实际输出:\n{help_text}"
        );
    }

    let self_test = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("run stage2_network_smoke.py --self-test");
    assert!(
        self_test.status.success(),
        "stage2_network_smoke.py --self-test 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&self_test.stderr)
    );
    let stdout = String::from_utf8_lossy(&self_test.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--self-test 必须输出合法 JSON: {e}\n原始输出:\n{stdout}"));
    assert_eq!(parsed["self_test"], "passed");
}

#[test]
fn stage3_soak_test_source_enforces_isolated_loopback_and_duration_bounds() {
    let src = read_repo_file("crates/yq-life/tests/stage3_soak.rs");
    for required in [
        "YQ_TEST_DATABASE_URL",
        "127.0.0.1",
        "yq_test",
        "YQ_SOAK_SECONDS",
        "10..=86_400",
        "assert_eq!(calls, 0)",
    ] {
        assert!(
            src.contains(required),
            "crates/yq-life/tests/stage3_soak.rs 必须保留安全与断言约束 `{required}`"
        );
    }
}

#[test]
fn soak_acceptance_and_release_criteria_record_b14_long_run_and_honest_boundary() {
    let soak_doc = read_repo_file("docs/soak-acceptance.md");
    for required in [
        "scripts/stage3_soak_runner.py",
        "scripts/stage2_network_smoke.py",
        "--duration-seconds",
        "--rounds",
        "V3-BATCH14-REPORT.md",
    ] {
        assert!(
            soak_doc.contains(required),
            "docs/soak-acceptance.md 缺少 B14 长跑入口或证据索引 `{required}`"
        );
    }

    let criteria_doc = read_repo_file("docs/release-criteria.md");
    assert!(
        criteria_doc.contains("V3-BATCH14-REPORT.md"),
        "docs/release-criteria.md 应在 P-3 条目索引 V3-BATCH14-REPORT.md"
    );
}
