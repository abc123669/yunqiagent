// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-12（`yq-mcp` 3.0.x 决策：不纳入 3.0.0 / 3.0.x，正式归入 3.1 路线图）自动化守门测试。
//!
//! 守门目标：
//! 1. 工作区根清单 `Cargo.toml` 与 `SPEC.md`（§12 / §16 / §18）明确标注 `yq-mcp`
//!    不纳入 3.0.0 / 3.0.x，归入 3.1 路线图，且仓库中不存在未审计的半成品 `crates/yq-mcp`。
//! 2. `README.md`、`CHANGELOG.md`、`packaging/RELEASE-NOTES.md`、`packaging/PACK-README.md`、
//!    `docs/first-usable.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md` 全套口径一致。
//! 3. `docs/mcp-roadmap.md` 完整留存 GAP-12 决策评估依据与 3.1 接入前置条件（stdio /
//!    Streamable HTTP、动态区注入 + KV-cache 固定区 SHA256 零污染、`[remote_auth]` 与
//!    `WorkspaceBoundary` / 进程树回收审计、与 `yq-plugin` 3.1 扩展运行时统一）。
//! 4. 真实 `yunqiagent config --init` / `config` 子进程（隔离临时 HOME）不生成虚假的
//!    `[mcp]` 配置段或误导性 `mcp_servers.toml` 提示，确保运行时与文档诚实一致。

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

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yq-b11-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn spec_and_cargo_toml_explicitly_defer_yq_mcp_to_v3_1_roadmap() {
    let root = repo_root();

    // 1) 确认工作区中不存在未纳入/半成品 crates/yq-mcp，且 yq-cli / yq-core 均无依赖
    assert!(
        !root.join("crates/yq-mcp").exists(),
        "GAP-12 决策为不纳入 3.0.x，不应存在半成品 crates/yq-mcp 目录"
    );
    let root_cargo = read_repo_file("Cargo.toml");
    assert!(
        !root_cargo.contains("\"crates/yq-mcp\""),
        "根 Cargo.toml workspace.members 不应包含 crates/yq-mcp"
    );
    for crate_cargo in ["crates/yq-cli/Cargo.toml", "crates/yq-core/Cargo.toml"] {
        let text = read_repo_file(crate_cargo);
        assert!(
            !text.contains("yq-mcp"),
            "{crate_cargo} 不应引用未纳入 3.0.x 的 yq-mcp"
        );
    }

    // 2) 根 Cargo.toml 顶部注释中对 yq-mcp 的预留说明须明确标注 GAP-12 与 3.1 路线图
    let mcp_comment_line = root_cargo
        .lines()
        .find(|line| line.contains("yq-mcp"))
        .expect("根 Cargo.toml 应保留 yq-mcp 预留注释以便溯源");
    assert!(
        mcp_comment_line.contains("3.1") && mcp_comment_line.contains("GAP-12"),
        "Cargo.toml 中 yq-mcp 注释必须明确标注 GAP-12 与 3.1 路线图，实际行：\n{mcp_comment_line}"
    );

    // 3) SPEC.md §12 必须显式给出 GAP-12 决策声明（与 §11 GAP-09 体例一致）
    let spec = read_repo_file("SPEC.md");
    let sec12_start = spec
        .find("## 十二、MCP 集成（仅客户端）")
        .expect("SPEC.md 缺少第十二节");
    let sec13_start = spec
        .find("## 十三、Persona 系统")
        .expect("SPEC.md 缺少第十三节");
    let sec12 = &spec[sec12_start..sec13_start];
    for required in [
        "GAP-12",
        "3.0.0",
        "3.0.x",
        "3.1",
        "yq-mcp",
        "mcp_servers.toml",
        "路线图",
    ] {
        assert!(
            sec12.contains(required),
            "SPEC.md §12 缺少 GAP-12 决策声明关键词 `{required}`，当前内容：\n{sec12}"
        );
    }

    // 4) SPEC.md §16 目录树与 §18 开发阶段也须明确标注 yq-mcp 归属 3.1 路线图
    let sec16_line = spec
        .lines()
        .find(|line| line.contains("yq-mcp/"))
        .expect("SPEC.md §16 应保留 yq-mcp/ 目录规划行");
    assert!(
        sec16_line.contains("3.1"),
        "SPEC.md §16 的 yq-mcp/ 目录行应标注 3.1 路线图，实际行：\n{sec16_line}"
    );
    let sec18_line = spec
        .lines()
        .find(|line| line.contains("阶段四：") && line.contains("yq-mcp"))
        .expect("SPEC.md §18 应保留阶段四规划行");
    assert!(
        sec18_line.contains("3.1"),
        "SPEC.md §18 阶段四行应明确标注 yq-mcp 延后至 3.1，实际行：\n{sec18_line}"
    );
}

#[test]
fn readme_release_and_status_docs_align_on_gap12_mcp_v3_1_roadmap() {
    // 1) README.md 须明确标注 GAP-12 / yq-mcp 不纳入 3.0.x 并归入 3.1 路线图，且说明不加载 mcp_servers.toml
    let readme = read_repo_file("README.md");
    for required in ["yq-mcp", "3.1", "mcp_servers.toml", "docs/mcp-roadmap.md"] {
        assert!(
            readme.contains(required),
            "README.md 缺少 GAP-12 MCP 3.1 路线图口径关键项 `{required}`"
        );
    }

    // 2) 全套用户指南、发布说明、打包 README、研发状态与升级台账保持同一口径
    for rel in [
        "CHANGELOG.md",
        "packaging/RELEASE-NOTES.md",
        "packaging/PACK-README.md",
        "docs/first-usable.md",
        "docs/rd-status.md",
        "docs/upgrade-ledger.md",
    ] {
        let text = read_repo_file(rel);
        assert!(
            text.contains("yq-mcp") && text.contains("3.1"),
            "{rel} 必须明确说明 yq-mcp 归入 3.1 路线图"
        );
        assert!(
            text.contains("GAP-12"),
            "{rel} 必须引用 GAP-12 决策条目以保持跨文档可追溯"
        );
    }
}

#[test]
fn mcp_roadmap_adr_documents_decision_and_v3_1_prerequisites() {
    let adr_path = repo_root().join("docs/mcp-roadmap.md");
    assert!(
        adr_path.is_file(),
        "GAP-12 正式决策与 3.1 路线图文档必须存在: {}",
        adr_path.display()
    );
    let text = read_repo_file("docs/mcp-roadmap.md");
    for required in [
        "GAP-12",
        "3.0.0",
        "3.0.x",
        "3.1",
        "yq-mcp",
        "yq-plugin",
        "stdio",
        "Streamable HTTP",
        "mcp_servers.toml",
        "KV-cache",
        "SHA256",
        "remote_auth",
        "WorkspaceBoundary",
        "DIST-03",
    ] {
        assert!(
            text.contains(required),
            "docs/mcp-roadmap.md 缺少关键决策依据或 3.1 前置条件 `{required}`"
        );
    }
}

#[test]
fn runtime_config_template_does_not_claim_unwired_mcp_support() {
    let root = unique_temp_dir("mcp-config-honesty");
    let fake_home = root.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let bin = env!("CARGO_BIN_EXE_yunqiagent");

    let out_init = Command::new(bin)
        .args(["config", "--init"])
        .current_dir(&root)
        .env("HOME", &fake_home)
        .env_remove("USERPROFILE")
        .output()
        .expect("run yunqiagent config --init");
    assert!(
        out_init.status.success(),
        "yunqiagent config --init 应成功退出，stderr:\n{}",
        String::from_utf8_lossy(&out_init.stderr)
    );

    let cfg_path = fake_home.join(".yunqiagent").join("config.toml");
    let cfg_text = fs::read_to_string(&cfg_path).expect("读取隔离生成的 config.toml");
    assert!(
        !cfg_text.contains("[mcp]") && !cfg_text.contains("mcp_servers.toml"),
        "3.0.0 未纳入 yq-mcp，config --init 生成的默认模板不应宣称已支持 [mcp] / mcp_servers.toml"
    );

    let out_show = Command::new(bin)
        .arg("config")
        .current_dir(&root)
        .env("HOME", &fake_home)
        .env_remove("USERPROFILE")
        .output()
        .expect("run yunqiagent config");
    assert!(
        out_show.status.success(),
        "yunqiagent config 应成功退出，stderr:\n{}",
        String::from_utf8_lossy(&out_show.stderr)
    );
    let stdout = String::from_utf8_lossy(&out_show.stdout);
    assert!(
        !stdout.contains("mcp_servers.toml"),
        "3.0.0 未纳入 yq-mcp，yunqiagent config 输出不应出现误导性的 mcp_servers.toml 加载提示"
    );

    let _ = fs::remove_dir_all(&root);
}
