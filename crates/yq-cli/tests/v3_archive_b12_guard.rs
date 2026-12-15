// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B12（mc99 历史目录盘点与归档）自动化守门测试。
//!
//! 守门目标：
//! 1. `ARCHIVE-REPORT.md` 存在且逐一覆盖全部 8 个历史目录：
//!    `yunqiagent-{desktop,distributed,official-dev,partner-dev,providers,src-v2,src-v3,work}`。
//! 2. 每个目录均有明确的三选一结论（「并入 feat/v3.0」/「归档保留」/「废弃」）与 git/差异/磁盘依据。
//! 3. 明确警示两处生产活体依赖（`yunqiagent-work/pgdata` Docker 挂载与
//!    `yunqiagent-distributed/releases/core-v2-main-agy-1212` systemd 服务），严禁误删。
//! 4. 报告不含明文密钥或凭据片段（如 `sk-` / Bearer token / secret_ref 原值）。

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read_archive_report() -> String {
    let path = repo_root().join("ARCHIVE-REPORT.md");
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "B12 交付文档 ARCHIVE-REPORT.md 必须存在: {} ({e})",
            path.display()
        )
    })
}

const LEGACY_DIRS: [&str; 8] = [
    "yunqiagent-desktop",
    "yunqiagent-distributed",
    "yunqiagent-official-dev",
    "yunqiagent-partner-dev",
    "yunqiagent-providers",
    "yunqiagent-src-v2",
    "yunqiagent-src-v3",
    "yunqiagent-work",
];

#[test]
fn archive_report_covers_all_eight_legacy_directories_with_verdicts() {
    let report = read_archive_report();
    for dir in LEGACY_DIRS {
        assert!(
            report.contains(dir),
            "ARCHIVE-REPORT.md 缺少历史目录条目: {dir}"
        );
    }
    for verdict in ["并入 feat/v3.0", "归档保留", "废弃"] {
        assert!(
            report.contains(verdict),
            "ARCHIVE-REPORT.md 必须使用规范结论口径 `{verdict}`"
        );
    }
}

#[test]
fn archive_report_highlights_live_production_dependencies_and_no_delete_policy() {
    let report = read_archive_report();
    for required in [
        "yunqiagent-work/pgdata",
        "yunqiagent-pg",
        "core-v2-main-agy-1212",
        "yunqiagent-master-distributed.service",
        "yunqiagent-worker.service",
        "不直接删除",
    ] {
        assert!(
            report.contains(required),
            "ARCHIVE-REPORT.md 缺少生产活体依赖或防误删关键说明: `{required}`"
        );
    }
}

#[test]
fn archive_report_documents_merged_official_dev_fixes() {
    let report = read_archive_report();
    for marker in [
        "LLM-02",
        "LLM-03",
        "WKR-04",
        "WKR-06",
        "codex_quota",
        "spool",
    ] {
        assert!(
            report.contains(marker),
            "ARCHIVE-REPORT.md 须记录从 official-dev 并入主线的关键修复: `{marker}`"
        );
    }
}

#[test]
fn archive_report_contains_no_leaked_secrets() {
    let report = read_archive_report();
    for forbidden in ["sk-ant-", "sk-proj-", "Bearer ", "ghp_", "github_pat_"] {
        assert!(
            !report.contains(forbidden),
            "ARCHIVE-REPORT.md 不得包含疑似明文凭据前缀: `{forbidden}`"
        );
    }
}
