// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B16 产品化·发布工程与许可定案（P-5）自动化守门测试。
//!
//! 守门目标：
//! 1. BUSL-1.1 许可定案一致：`LICENSE`（标准 BSL-1.1 全文 + Change License=Apache-2.0 + Change Date=各版本发布日+4年）、
//!    `LICENSE-NOTICE`（非商用自由 + 商用授权联系方式为「云栖 · 见仓库 README 联系方式」且无编造邮箱/电话）、
//!    `LICENSE-APACHE` 保留且旧 `LICENSE-MIT` 已移除；根 `Cargo.toml` 与全部 19 个工作区 crate 统一 `BUSL-1.1`。
//! 2. 全仓库源码与脚本（`crates/**/*.rs`、`scripts/*.{rs,sh,py,ps1}`、`systemd/install-official.sh`）均携带
//!    `SPDX-License-Identifier: BUSL-1.1` 头。
//! 3. `scripts/package-first-usable.sh` 强制执行版本号三处一致性检查（二进制 `--version` / 包名 / 标签 + `Cargo.toml`），
//!    错配版本号或错配标签时必须 fail-closed 非零退出；并产出含校验命令说明的 `SHA256SUMS`。
//! 4. `packaging/RELEASE-NOTES.md` 覆盖对外上线路径（新装、升级、回滚、反馈与商用授权），
//!    `docs/release-rollback.md` 完整记录隔离真机升级与回滚演练实录。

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

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display())) {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn busl_1_1_license_files_cargo_and_notice_are_consistent() {
    let root = repo_root();

    // 1) LICENSE 为标准 BSL-1.1 全文 + 既定附加参数
    let license = read_repo_file("LICENSE");
    for required in [
        "Business Source License 1.1",
        "MariaDB Corporation Ab",
        "Additional Use Grant:",
        "Change Date:",
        "Four (4) years",
        "各版本发布日 + 4 年",
        "Change License:",
        "Apache License, Version 2.0",
        "Apache-2.0",
        "Covenants of Licensor",
    ] {
        assert!(
            license.contains(required),
            "根目录 LICENSE 缺少 BSL-1.1 标准条款或参数 `{required}`"
        );
    }

    // 2) LICENSE-NOTICE 写明非商用自由使用与既定商用联系方式，且不编造邮箱/电话
    let notice = read_repo_file("LICENSE-NOTICE");
    for required in [
        "BUSL-1.1",
        "Apache-2.0",
        "各版本发布日 + 4 年",
        "非商用",
        "商用",
        "云栖 · 见仓库 README 联系方式",
    ] {
        assert!(
            notice.contains(required),
            "根目录 LICENSE-NOTICE 缺少关键声明 `{required}`"
        );
    }
    assert!(
        !notice.contains('@'),
        "LICENSE-NOTICE 不得编造邮箱地址，联系方式应统一指向 README"
    );

    // 3) 保留 LICENSE-APACHE（到期 Change License 全文），移除废弃 LICENSE-MIT
    assert!(
        root.join("LICENSE-APACHE").is_file(),
        "应保留 LICENSE-APACHE 作为 Change License 全文"
    );
    assert!(
        !root.join("LICENSE-MIT").exists(),
        "许可定案为 BUSL-1.1 后，应移除废弃的 LICENSE-MIT"
    );

    // 4) 根 Cargo.toml 与所有 workspace member crate 统一为 BUSL-1.1
    let root_cargo = read_repo_file("Cargo.toml");
    assert!(
        root_cargo.contains("license      = \"BUSL-1.1\"")
            || root_cargo.contains("license = \"BUSL-1.1\""),
        "根 Cargo.toml 必须设置 workspace.package.license = \"BUSL-1.1\""
    );
    assert!(
        !root_cargo.contains("MIT OR Apache-2.0"),
        "根 Cargo.toml 不得残留旧双许可 MIT OR Apache-2.0"
    );

    let crates_dir = root.join("crates");
    let mut member_count = 0usize;
    for entry in fs::read_dir(&crates_dir).expect("read crates/") {
        let path = entry.expect("entry").path();
        let manifest = path.join("Cargo.toml");
        if manifest.is_file() {
            member_count += 1;
            let text = fs::read_to_string(&manifest).expect("read crate Cargo.toml");
            assert!(
                text.contains("license.workspace") && text.contains("= true"),
                "{} 必须继承 workspace license",
                manifest.display()
            );
        }
    }
    assert_eq!(member_count, 19, "工作区应包含 19 个 crate 清单");
}

#[test]
fn all_rust_sources_and_scripts_carry_busl_spdx_header() {
    let root = repo_root();
    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut rs_files);
    collect_rs_files(&root.join("scripts"), &mut rs_files);
    assert!(
        rs_files.len() >= 180,
        "应扫描到全仓库 Rust 源码（当前 {} 个）",
        rs_files.len()
    );

    let mut missing_rs = Vec::new();
    for path in &rs_files {
        let text = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let head: String = text.lines().take(5).collect::<Vec<_>>().join("\n");
        if !head.contains("SPDX-License-Identifier: BUSL-1.1") {
            missing_rs.push(
                path.strip_prefix(&root)
                    .unwrap_or(path)
                    .display()
                    .to_string(),
            );
        }
    }
    assert!(
        missing_rs.is_empty(),
        "以下 Rust 源码缺少 `SPDX-License-Identifier: BUSL-1.1` 头：{missing_rs:?}"
    );

    // 校验 scripts/*.{sh,py,ps1} 与 systemd/install-official.sh
    let mut script_files = Vec::new();
    for entry in fs::read_dir(root.join("scripts")).expect("read scripts/") {
        let path = entry.expect("entry").path();
        if let Some(ext) = path.extension().and_then(|s| s.to_str())
            && matches!(ext, "sh" | "py" | "ps1")
        {
            script_files.push(path);
        }
    }
    script_files.push(root.join("systemd/install-official.sh"));

    let mut missing_scripts = Vec::new();
    for path in &script_files {
        let text = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let trimmed = text.trim_start_matches('\u{feff}');
        let head: String = trimmed.lines().take(5).collect::<Vec<_>>().join("\n");
        if !head.contains("SPDX-License-Identifier: BUSL-1.1") {
            missing_scripts.push(
                path.strip_prefix(&root)
                    .unwrap_or(path)
                    .display()
                    .to_string(),
            );
        }
    }
    assert!(
        missing_scripts.is_empty(),
        "以下脚本缺少 `SPDX-License-Identifier: BUSL-1.1` 头：{missing_scripts:?}"
    );
}

#[test]
fn package_script_enforces_version_consistency_and_checksum_instructions() {
    let root = repo_root();
    let script = read_repo_file("scripts/package-first-usable.sh");
    for required in [
        "LICENSE",
        "LICENSE-NOTICE",
        "LICENSE-APACHE",
        "SHA256SUMS",
        "sha256sum -c --strict",
        "Get-FileHash -Algorithm SHA256",
        "--version",
        "--tag",
        "版本一致性校验失败",
        "BUSL-1.1",
    ] {
        assert!(
            script.contains(required),
            "scripts/package-first-usable.sh 缺少标准化打包要素 `{required}`"
        );
    }

    let workflow = read_repo_file(".github/workflows/release-packs.yml");
    for required in [
        "LICENSE-NOTICE",
        "PACK_TAG",
        "sha256sum -c --strict SHA256SUMS",
        "版本一致性校验失败",
        "BUSL-1.1",
    ] {
        assert!(
            workflow.contains(required),
            ".github/workflows/release-packs.yml 缺少发布一致性或校验要素 `{required}`"
        );
    }

    // 真实运行脚本反向检验：错配 --version 与错配 --tag 均必须 fail-closed 失败退出
    let bad_ver = Command::new("bash")
        .current_dir(&root)
        .args([
            "scripts/package-first-usable.sh",
            "--version",
            "9.9.9",
            "--target",
            "x86_64-unknown-linux-gnu",
        ])
        .output()
        .expect("run package-first-usable.sh with mismatched --version");
    assert!(
        !bad_ver.status.success(),
        "错配 --version 9.9.9 必须失败退出"
    );
    let bad_ver_err = String::from_utf8_lossy(&bad_ver.stderr);
    assert!(
        bad_ver_err.contains("版本一致性校验失败"),
        "错配 --version 应给出清晰诊断，实得 stderr:\n{bad_ver_err}"
    );

    let bad_tag = Command::new("bash")
        .current_dir(&root)
        .args([
            "scripts/package-first-usable.sh",
            "--version",
            "3.0.0",
            "--tag",
            "v3.0.1",
            "--target",
            "x86_64-unknown-linux-gnu",
        ])
        .output()
        .expect("run package-first-usable.sh with mismatched --tag");
    assert!(!bad_tag.status.success(), "错配 --tag v3.0.1 必须失败退出");
    let bad_tag_err = String::from_utf8_lossy(&bad_tag.stderr);
    assert!(
        bad_tag_err.contains("版本一致性校验失败"),
        "错配 --tag 应给出清晰诊断，实得 stderr:\n{bad_tag_err}"
    );
}

#[test]
fn release_notes_and_rollback_doc_cover_external_launch_path_and_drill_record() {
    let notes = read_repo_file("packaging/RELEASE-NOTES.md");
    for required in [
        "BUSL-1.1",
        "Apache-2.0",
        "各版本发布日 + 4 年",
        "云栖 · 见仓库 README 联系方式",
        "新装用户怎么装",
        "已有用户怎么升",
        "出问题怎么回滚",
        "在哪反馈",
        "SHA256SUMS",
        "sha256sum -c",
        "quickstart.sh",
        "pg_dump",
        "pg_restore",
        "release-rollback.md",
        "issues",
    ] {
        assert!(
            notes.contains(required),
            "packaging/RELEASE-NOTES.md 缺少对外上线路径关键内容 `{required}`"
        );
    }

    let rollback = read_repo_file("docs/release-rollback.md");
    for required in [
        "隔离真机升级与回滚演练实录",
        "yq-b16-drill-pg",
        "8c0c1f7",
        "pre-upgrade.dump",
        "024",
        "029",
        "migration 24 was previously applied",
        "yq_drill_rollback",
        "/health",
        "/api/v1/status",
        "SHA256SUMS",
    ] {
        assert!(
            rollback.contains(required),
            "docs/release-rollback.md 缺少隔离演练实录关键证据 `{required}`"
        );
    }

    let readme = read_repo_file("README.md");
    for required in ["BUSL-1.1", "LICENSE-NOTICE", "Apache-2.0", "联系方式"] {
        assert!(
            readme.contains(required),
            "README.md 缺少 BUSL-1.1 许可与联系方式声明 `{required}`"
        );
    }
}
