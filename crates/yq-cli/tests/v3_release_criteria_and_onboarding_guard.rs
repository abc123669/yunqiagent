// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B13 产品化·上线门槛（`docs/release-criteria.md`）与首次启动引导（空配置/空库 + `[life]` 默认策略对齐）自动化守门测试。
//!
//! 守门目标：
//! 1. `docs/release-criteria.md` 覆盖 `docs/PRODUCT-GAPS.md` 全部 `P-1`..`P-7`，清晰区分
//!    「上线必备项」与「可标注边界项」，逐条使用 `- [x]` / `- [ ]` 复选框，并如实保持未验收项为 `[ ]`。
//! 2. `README.md` 与 `docs/quickstart.md` 与源码 `[life]` 默认策略（`enabled = false`）一致，
//!    写清一键开启、隐私边界与随时可关闭/清空方法，并索引 `docs/release-criteria.md`。
//! 3. 隔离临时 `HOME` 下空配置启动（`config`、`repl`、`migrate`、`gateway`）均给出清晰首次启动引导
//!    （生成模板 + 如何开启生活系统 + 隐私边界与可关闭声明），不出现占位用户名 `<用户名>` 撞库报错。
//! 4. `config --init` 生成含 `[life]` 默认关闭与隐私注释的模板，支持 `--init --enable-life` 一键开启，
//!    并可与 `life enable` / `life disable` / `life status` 无损往返。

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
        "yq-b13-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 构造隔离的最小环境变量命令（不继承宿主机 `DATABASE_URL` / `YQ_LLM_*` / `YQ_LIFE_*` / `HOME`）。
fn isolated_cmd(bin: &str, home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd).env_clear().env("HOME", home).env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
    );
    cmd
}

#[test]
fn release_criteria_doc_covers_p1_to_p7_with_checklists_and_honest_boundaries() {
    let path = repo_root().join("docs/release-criteria.md");
    assert!(path.is_file(), "上线门槛文档必须存在: {}", path.display());
    let text = read_repo_file("docs/release-criteria.md");

    // 1) 必须覆盖 PRODUCT-GAPS.md 的全部 P-1..P-7 编号
    for gap in ["P-1", "P-2", "P-3", "P-4", "P-5", "P-6", "P-7"] {
        assert!(
            text.contains(gap),
            "docs/release-criteria.md 必须逐项覆盖 {gap}"
        );
    }

    // 2) 必须明确区分「必备项」与「可标注边界项」，并包含可勾选复选框
    for kw in [
        "必备项",
        "可标注边界项",
        "PRODUCT-GAPS.md",
        "DIST-04",
        "yq-mcp",
        "yq-plugin",
        "zhparser",
        "BUSL-1.1",
        "SHA256SUMS",
        "[life]",
        "enabled = false",
        "docs/mcp-roadmap.md",
        "docs/chinese-retrieval-eval.md",
        "docs/release-rollback.md",
        "scripts/perf_baseline.py",
    ] {
        assert!(
            text.contains(kw),
            "docs/release-criteria.md 缺少关键条款或证据引用 `{kw}`"
        );
    }

    let checked_count = text
        .lines()
        .filter(|l| l.trim_start().starts_with("- [x]"))
        .count();
    let unchecked_count = text
        .lines()
        .filter(|l| l.trim_start().starts_with("- [ ]"))
        .count();
    assert!(
        checked_count >= 10,
        "docs/release-criteria.md 应包含已实证闭环的 `- [x]` 条目（当前 {checked_count}）"
    );
    assert!(
        unchecked_count >= 5,
        "docs/release-criteria.md 必须诚实保留未实测阻塞项为 `- [ ]`（当前 {unchecked_count}），绝不伪装通过"
    );

    // 3) 诚实守门：未完成真机/真渠道验收的阻塞项不得被误勾为 [x]
    for must_remain_unchecked in ["P-1.1", "P-1.2", "P-3.2", "P-4.3", "P-5.3"] {
        let line = text
            .lines()
            .find(|l| l.contains(must_remain_unchecked) && l.trim_start().starts_with("- ["))
            .unwrap_or_else(|| {
                panic!("docs/release-criteria.md 缺少复选框条目 `{must_remain_unchecked}`")
            });
        assert!(
            line.trim_start().starts_with("- [ ]"),
            "未真机/真渠道验收项 `{must_remain_unchecked}` 必须保持 `- [ ]`，实际行：{line}"
        );
    }
}

#[test]
fn readme_and_quickstart_align_with_life_default_policy_and_privacy_controls() {
    let readme = read_repo_file("README.md");
    for required in [
        "[life]",
        "enabled = false",
        "yunqiagent life enable",
        "yunqiagent life disable",
        "docs/release-criteria.md",
        "隐私",
    ] {
        assert!(
            readme.contains(required),
            "README.md 未与 [life] 默认策略、隐私边界或上线门槛对齐，缺少 `{required}`"
        );
    }

    let quickstart = read_repo_file("docs/quickstart.md");
    for required in [
        "[life]",
        "enabled = false",
        "yunqiagent config --init",
        "yunqiagent life enable",
        "yunqiagent life disable",
        "YQ_LIFE_ENABLED=false",
        "yunqiagent life clear",
        "隐私",
        "docs/release-criteria.md",
    ] {
        assert!(
            quickstart.contains(required),
            "docs/quickstart.md 未与 [life] 默认策略、首次引导与隐私声明对齐，缺少 `{required}`"
        );
    }
}

#[test]
fn cli_empty_config_shows_onboarding_guide_on_config_and_startup_entries() {
    let root = unique_temp_dir("empty-config-guide");
    let fake_home = root.join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let bin = env!("CARGO_BIN_EXE_yunqiagent");

    // 1) 空配置运行 `yunqiagent config`：退出 0，展示 [life] 默认关闭 + 首次启动引导
    let out_cfg = isolated_cmd(bin, &fake_home, &root)
        .arg("config")
        .output()
        .expect("run yunqiagent config");
    assert!(
        out_cfg.status.success(),
        "yunqiagent config 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_cfg.stderr)
    );
    let cfg_stdout = String::from_utf8_lossy(&out_cfg.stdout);
    for expected in [
        "首次启动引导",
        "yunqiagent config --init",
        "yunqiagent life enable",
        "yunqiagent life disable",
        "隐私",
        "enabled = false",
    ] {
        assert!(
            cfg_stdout.contains(expected),
            "空配置执行 `yunqiagent config` 应输出首次启动引导关键词 `{expected}`，实际输出：\n{cfg_stdout}"
        );
    }

    // 2) 空配置运行 `repl` / `migrate` / `gateway`：快速报错并输出首次启动引导，绝不拿 `<用户名>` 撞库
    for subcmd in ["repl", "migrate", "gateway"] {
        let out = isolated_cmd(bin, &fake_home, &root)
            .arg(subcmd)
            .output()
            .unwrap_or_else(|e| panic!("run yunqiagent {subcmd}: {e}"));
        assert!(
            !out.status.success(),
            "空配置执行 `yunqiagent {subcmd}` 应以非零退出并引导配置"
        );
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("password authentication failed for user \"<用户名>\""),
            "空配置执行 `yunqiagent {subcmd}` 不应拿占位符 `<用户名>` 撞库报错，实际输出：\n{combined}"
        );
        for expected in [
            "首次启动引导",
            "yunqiagent config --init",
            "yunqiagent life enable",
            "yunqiagent life disable",
            "隐私",
        ] {
            assert!(
                combined.contains(expected),
                "空配置执行 `yunqiagent {subcmd}` 引导缺少 `{expected}`，实际输出：\n{combined}"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_config_init_writes_documented_life_default_and_supports_enable_life_flag() {
    let root = unique_temp_dir("config-init-life");
    let home_default = root.join("home-default");
    let home_enabled = root.join("home-enabled");
    fs::create_dir_all(&home_default).unwrap();
    fs::create_dir_all(&home_enabled).unwrap();
    let bin = env!("CARGO_BIN_EXE_yunqiagent");

    // A) 默认 `config --init`：[life].enabled = false + 引导文案
    let out_init = isolated_cmd(bin, &home_default, &root)
        .args(["config", "--init"])
        .output()
        .expect("run config --init");
    assert!(
        out_init.status.success(),
        "config --init 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_init.stderr)
    );
    let init_stdout = String::from_utf8_lossy(&out_init.stdout);
    for expected in [
        "yunqiagent life enable",
        "yunqiagent life disable",
        "隐私",
        "yunqiagent migrate",
    ] {
        assert!(
            init_stdout.contains(expected),
            "`config --init` 输出应包含首次引导项 `{expected}`，实际：\n{init_stdout}"
        );
    }

    let cfg_path = home_default.join(".yunqiagent/config.toml");
    let cfg_text = fs::read_to_string(&cfg_path).expect("读取生成的 config.toml");
    assert!(
        cfg_text.contains("[life]") && cfg_text.contains("enabled = false"),
        "默认生成的 config.toml 必须包含 `[life]` 与 `enabled = false`，实际：\n{cfg_text}"
    );
    assert!(
        cfg_text.contains("隐私") && cfg_text.contains("life disable"),
        "默认生成的 config.toml 必须包含隐私边界与可关闭注释"
    );

    // 验证 `life status` 识别为关闭，且 `life enable` / `life disable` 往返无损
    let out_status = isolated_cmd(bin, &home_default, &root)
        .args(["life", "status"])
        .output()
        .expect("run life status");
    assert!(out_status.status.success());
    let status_text = String::from_utf8_lossy(&out_status.stdout);
    assert!(
        status_text.contains("已关闭"),
        "默认模板下 life status 应为已关闭，实际：\n{status_text}"
    );

    let out_enable = isolated_cmd(bin, &home_default, &root)
        .args(["life", "enable"])
        .output()
        .expect("run life enable");
    assert!(out_enable.status.success());
    let cfg_after_enable = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        cfg_after_enable.contains("enabled = true") && cfg_after_enable.contains("隐私"),
        "`life enable` 应将 [life].enabled 改为 true 并保留隐私注释"
    );

    let out_disable = isolated_cmd(bin, &home_default, &root)
        .args(["life", "disable"])
        .output()
        .expect("run life disable");
    assert!(out_disable.status.success());
    let cfg_after_disable = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        cfg_after_disable.contains("enabled = false") && cfg_after_disable.contains("隐私"),
        "`life disable` 应改回 enabled = false 并保留隐私注释"
    );

    // B) `config --init --enable-life`：一键生成并开启生活系统
    let out_init_on = isolated_cmd(bin, &home_enabled, &root)
        .args(["config", "--init", "--enable-life"])
        .output()
        .expect("run config --init --enable-life");
    assert!(
        out_init_on.status.success(),
        "config --init --enable-life 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_init_on.stderr)
    );
    let cfg_on_text =
        fs::read_to_string(home_enabled.join(".yunqiagent/config.toml")).expect("read config");
    assert!(
        cfg_on_text.contains("[life]") && cfg_on_text.contains("enabled = true"),
        "`config --init --enable-life` 应写入 `[life]` 与 `enabled = true`，实际：\n{cfg_on_text}"
    );
    let out_show_on = isolated_cmd(bin, &home_enabled, &root)
        .arg("config")
        .output()
        .expect("run config");
    assert!(out_show_on.status.success());
    let show_on_stdout = String::from_utf8_lossy(&out_show_on.stdout);
    assert!(
        show_on_stdout.contains("已开启") && show_on_stdout.contains("yunqiagent life disable"),
        "开启态 `yunqiagent config` 应明确显示已开启与关闭方式，实际：\n{show_on_stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_repl_missing_llm_key_with_db_configured_also_shows_onboarding_guide() {
    let root = unique_temp_dir("missing-llm-key");
    let fake_home = root.join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let bin = env!("CARGO_BIN_EXE_yunqiagent");

    let out = isolated_cmd(bin, &fake_home, &root)
        .env(
            "DATABASE_URL",
            "postgres://testuser:testpass@127.0.0.1:1/testdb",
        )
        .arg("repl")
        .output()
        .expect("run repl with DATABASE_URL but missing YQ_LLM_API_KEY");
    assert!(
        !out.status.success(),
        "缺少 LLM API Key 时 repl 应快速失败并给出引导"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for expected in [
        "首次启动引导",
        "YQ_LLM_API_KEY",
        "yunqiagent config --init",
        "yunqiagent life enable",
        "隐私",
    ] {
        assert!(
            combined.contains(expected),
            "缺少 LLM API Key 时引导缺少 `{expected}`，实际：\n{combined}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}
