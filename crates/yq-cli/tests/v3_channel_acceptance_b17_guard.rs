// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B17 产品化·真实渠道端到端验收（OneBot v11 协议级 + 上线验收清单）自动化守门测试。
//!
//! 守门目标：
//! 1. `scripts/onebot_v11_e2e_acceptance.py` 存在、带 BUSL-1.1 SPDX 头、离线 `--self-test` 通过，
//!    且包含对宿主机 HOME 与生产 PG 容器 `yunqiagent-pg` 的 fail-closed 防护；
//! 2. `docs/channel-acceptance-checklist.md` 存在且完整覆盖 S0..S9 + S-NEG 的命令、期望、输出位置、
//!    红线声明与真号次路径诚实缺口说明；
//! 3. `docs/release-criteria.md` 已索引 `docs/channel-acceptance-checklist.md` 与 `V3-B17-REPORT.md`，
//!    且在缺少真实 QQ 测试小号前诚实保持 `P-1.1`..`P-1.4` 为 `- [ ]`。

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
fn onebot_v11_e2e_simulator_script_passes_offline_self_test() {
    let script = repo_root().join("scripts/onebot_v11_e2e_acceptance.py");
    assert!(
        script.is_file(),
        "OneBot v11 端到端模拟脚本必须存在: {}",
        script.display()
    );

    let text = read_repo_file("scripts/onebot_v11_e2e_acceptance.py");
    for required in [
        "SPDX-License-Identifier: BUSL-1.1",
        "yunqiagent-pg",
        "send_private_msg",
        "send_group_msg",
        "delete_msg",
        "get_status",
        "group_recall",
        "partner_outbox",
        "life_reminders",
        "/request-write",
        "/confirm",
        "--verify-failure-reproducible",
    ] {
        assert!(
            text.contains(required),
            "scripts/onebot_v11_e2e_acceptance.py 缺少关键能力或防护 `{required}`"
        );
    }

    let out = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("spawn python3 --self-test");
    assert!(
        out.status.success(),
        "onebot_v11_e2e_acceptance.py --self-test 必须通过，stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn channel_acceptance_checklist_covers_all_scenarios_and_honest_real_qq_gap() {
    let checklist = read_repo_file("docs/channel-acceptance-checklist.md");
    for required in [
        "scripts/onebot_v11_e2e_acceptance.py",
        "1903780610",
        "1905278430",
        "yunqiagent-pg",
        "**S0**",
        "**S1**",
        "**S2**",
        "**S3**",
        "**S4**",
        "**S5**",
        "**S6**",
        "**S7**",
        "**S8**",
        "**S9**",
        "**S-NEG**",
        "get_status",
        "delete_msg",
        "partner_outbox",
        "life remind add",
        "/request-write",
        "/confirm",
        "[cid:",
        "summary.json",
        "ws_trace.jsonl",
        "serve.log",
        "serve-degrade.log",
        "napcatf",
    ] {
        assert!(
            checklist.contains(required),
            "docs/channel-acceptance-checklist.md 缺少关键条款 `{required}`"
        );
    }
}

#[test]
fn release_criteria_records_b17_evidence_while_keeping_real_qq_p1_honestly_unchecked() {
    let criteria = read_repo_file("docs/release-criteria.md");
    assert!(
        criteria.contains("docs/channel-acceptance-checklist.md")
            && criteria.contains("V3-B17-REPORT.md"),
        "docs/release-criteria.md 应索引 B17 协议级验收清单与报告"
    );
    for p1_item in ["P-1.1", "P-1.2", "P-1.3", "P-1.4"] {
        let line = criteria
            .lines()
            .find(|l| l.contains(p1_item) && l.trim_start().starts_with("- ["))
            .unwrap_or_else(|| panic!("docs/release-criteria.md 缺少 `{p1_item}`"));
        assert!(
            line.trim_start().starts_with("- [ ]"),
            "缺少真实 QQ 测试小号前 `{p1_item}` 必须诚实保持 `- [ ]`，实际行：{line}"
        );
    }
}
