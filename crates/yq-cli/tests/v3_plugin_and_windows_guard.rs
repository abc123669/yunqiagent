// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-09（yq-plugin 3.0.0 策略与工具链口径）与 GAP-10（Windows 配置目录
//! HOME → USERPROFILE 统一回退与实验性边界）自动化守门测试。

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
        "yq-b7-{tag}-{}-{}",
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
fn cli_config_falls_back_from_home_to_userprofile_without_cwd_divergence() {
    let root = unique_temp_dir("cli-config-fallback");
    let cwd = root.join("cwd");
    let fake_profile = root.join("win-profile");
    let fake_home = root.join("explicit-home");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&fake_profile).unwrap();
    fs::create_dir_all(&fake_home).unwrap();

    let bin = env!("CARGO_BIN_EXE_yunqiagent");
    let expected_profile_cfg = fake_profile.join(".yunqiagent").join("config.toml");
    let unexpected_cwd_cfg = cwd.join(".yunqiagent").join("config.toml");

    // 1) HOME 未设置 + USERPROFILE 有值：必须落到 USERPROFILE/.yunqiagent/config.toml，不得落入 cwd
    let out_show = Command::new(bin)
        .arg("config")
        .current_dir(&cwd)
        .env_remove("HOME")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent config without HOME");
    assert!(
        out_show.status.success(),
        "yunqiagent config 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_show.stderr)
    );
    let stdout_show = String::from_utf8_lossy(&out_show.stdout);
    assert!(
        stdout_show.contains(&expected_profile_cfg.display().to_string()),
        "HOME 缺失时 CLI 必须回退 USERPROFILE，期望路径 `{}`，实际输出：\n{}",
        expected_profile_cfg.display(),
        stdout_show
    );

    // 1b) config --init 也必须写入 USERPROFILE/.yunqiagent/config.toml，而不是 cwd/.yunqiagent/config.toml
    let out_init = Command::new(bin)
        .args(["config", "--init"])
        .current_dir(&cwd)
        .env_remove("HOME")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent config --init without HOME");
    assert!(
        out_init.status.success(),
        "yunqiagent config --init 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_init.stderr)
    );
    assert!(
        expected_profile_cfg.is_file(),
        "HOME 缺失时 config --init 必须在 USERPROFILE 下生成 `{}`",
        expected_profile_cfg.display()
    );
    assert!(
        !unexpected_cwd_cfg.exists(),
        "HOME 缺失但 USERPROFILE 存在时，绝不能把配置写到当前目录 `{}`",
        unexpected_cwd_cfg.display()
    );

    // 2) HOME 为空串/空白 + USERPROFILE 有值：同样回退到 USERPROFILE
    let out_empty_home = Command::new(bin)
        .arg("config")
        .current_dir(&cwd)
        .env("HOME", "   ")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent config with blank HOME");
    assert!(out_empty_home.status.success());
    let stdout_empty = String::from_utf8_lossy(&out_empty_home.stdout);
    assert!(
        stdout_empty.contains(&expected_profile_cfg.display().to_string()),
        "HOME 为空白时也必须回退 USERPROFILE，期望 `{}`，实际输出：\n{}",
        expected_profile_cfg.display(),
        stdout_empty
    );

    // 3) HOME 与 USERPROFILE 同时存在：HOME 优先（HOME → USERPROFILE 顺序）
    let expected_home_cfg = fake_home.join(".yunqiagent").join("config.toml");
    let out_both = Command::new(bin)
        .arg("config")
        .current_dir(&cwd)
        .env("HOME", &fake_home)
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent config with both HOME and USERPROFILE");
    assert!(out_both.status.success());
    let stdout_both = String::from_utf8_lossy(&out_both.stdout);
    assert!(
        stdout_both.contains(&expected_home_cfg.display().to_string()),
        "HOME 与 USERPROFILE 同时存在时 HOME 必须优先，期望 `{}`，实际输出：\n{}",
        expected_home_cfg.display(),
        stdout_both
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_persona_and_checkpoint_follow_home_then_userprofile_fallback() {
    let root = unique_temp_dir("cli-persona-checkpoint-fallback");
    let cwd = root.join("cwd");
    let fake_profile = root.join("win-profile");
    let profile_yq = fake_profile.join(".yunqiagent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&profile_yq).unwrap();

    // 在 USERPROFILE/.yunqiagent/persona.toml 写入可识别的称呼
    fs::write(
        profile_yq.join("persona.toml"),
        "name = \"WinProfileBot\"\naddress = \"WinProfileUser\"\nlanguage = \"zh-CN\"\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_yunqiagent");

    // 1) persona show 在 HOME 缺失时必须读到 USERPROFILE/.yunqiagent/persona.toml
    let out_persona = Command::new(bin)
        .args(["persona", "show"])
        .current_dir(&cwd)
        .env_remove("HOME")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent persona show without HOME");
    assert!(
        out_persona.status.success(),
        "persona show 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_persona.stderr)
    );
    let stdout_persona = String::from_utf8_lossy(&out_persona.stdout);
    assert!(
        stdout_persona.contains("WinProfileBot") && stdout_persona.contains("WinProfileUser"),
        "HOME 缺失时 persona show 必须从 USERPROFILE/.yunqiagent/persona.toml 读取，实际输出：\n{stdout_persona}"
    );

    // 2) checkpoint 在 HOME="" 空白串时必须指向 USERPROFILE/.yunqiagent/checkpoints
    let expected_cp_dir = profile_yq.join("checkpoints");
    let out_cp = Command::new(bin)
        .arg("checkpoint")
        .current_dir(&cwd)
        .env("HOME", "")
        .env("USERPROFILE", &fake_profile)
        .env_remove("YQ_CHECKPOINT_DIR")
        .output()
        .expect("run yunqiagent checkpoint with empty HOME");
    assert!(
        out_cp.status.success(),
        "checkpoint 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&out_cp.stderr)
    );
    let stdout_cp = String::from_utf8_lossy(&out_cp.stdout);
    assert!(
        stdout_cp.contains(&expected_cp_dir.display().to_string()),
        "HOME 为空串时 checkpoint 必须回退 USERPROFILE，期望 `{}`，实际输出：\n{stdout_cp}",
        expected_cp_dir.display()
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn yq_plugin_v3_experimental_strategy_is_consistent_across_crate_and_docs() {
    // 1) 确认 3.0.0 策略与依赖图一致：yq-cli 与 yq-core 均未半途接入 yq-plugin
    let cli_cargo = read_repo_file("crates/yq-cli/Cargo.toml");
    let core_cargo = read_repo_file("crates/yq-core/Cargo.toml");
    assert!(
        !cli_cargo.contains("yq-plugin") && !core_cargo.contains("yq-plugin"),
        "3.0.0 策略将 yq-plugin 定位为独立实验库，yq-cli / yq-core 不得未完整审计即引入依赖"
    );

    // 2) crates/yq-plugin 自身清单、README 与 lib.rs 必须明确标注 3.0.0 实验性独立库与 wasm 工具链分裂
    let plugin_cargo = read_repo_file("crates/yq-plugin/Cargo.toml");
    assert!(
        plugin_cargo.contains("default = []"),
        "yq-plugin 必须保持 default = []（默认不启用 wasm）"
    );
    assert!(
        plugin_cargo.contains("实验性") && plugin_cargo.contains("1.97"),
        "crates/yq-plugin/Cargo.toml 必须明确标注 3.0.0 实验性状态及 wasm 需 rustc >= 1.97"
    );

    let plugin_lib = read_repo_file("crates/yq-plugin/src/lib.rs");
    for required in ["3.0.0", "实验性", "3.1", "1.97", "1.90.0"] {
        assert!(
            plugin_lib.contains(required),
            "crates/yq-plugin/src/lib.rs 文档注释缺少 3.0.0 策略说明 `{required}`"
        );
    }

    let plugin_readme_path = repo_root().join("crates/yq-plugin/README.md");
    assert!(
        plugin_readme_path.is_file(),
        "缺少 crates/yq-plugin/README.md 说明 3.0.0 实验性边界、工具链分裂与 3.1 接入路线"
    );
    let plugin_readme = read_repo_file("crates/yq-plugin/README.md");
    for required in ["3.0.0", "实验性", "未接入", "3.1", "1.90.0", "1.97"] {
        assert!(
            plugin_readme.contains(required),
            "crates/yq-plugin/README.md 缺少 `{required}`"
        );
    }

    // 3) SPEC.md §11 必须明确说明 3.0.0 当前落地状态，避免读者误以为 plugins/ 已接入运行时
    let spec = read_repo_file("SPEC.md");
    for required in ["3.0.0", "yq-plugin", "实验性", "3.1", "1.97"] {
        assert!(
            spec.contains(required),
            "SPEC.md 缺少对 yq-plugin 3.0.0 实验性策略的标注 `{required}`"
        );
    }

    // 4) 核心用户入口与发布文档保持同一口径
    for rel in [
        "README.md",
        "packaging/RELEASE-NOTES.md",
        "packaging/PACK-README.md",
        "docs/first-usable.md",
        "docs/rd-status.md",
        "docs/upgrade-ledger.md",
    ] {
        let text = read_repo_file(rel);
        assert!(
            text.contains("yq-plugin") && text.contains("未接入"),
            "{rel} 必须明确说明 yq-plugin 在 3.0.0 未接入运行时"
        );
        assert!(
            text.contains("1.97"),
            "{rel} 必须说明 yq-plugin --features wasm 需要 rustc >= 1.97（与 rust-toolchain.toml 1.90.0 隔离）"
        );
    }
}

#[test]
fn windows_home_fallback_and_experimental_boundaries_are_consistent_in_docs() {
    // 1) 旧分叉表述不得再出现在用户文档中
    for rel in [
        "docs/first-usable.md",
        "docs/quickstart.md",
        "packaging/PACK-README.md",
    ] {
        let text = read_repo_file(rel);
        for stale in [
            "命令只认 `HOME`",
            "CLI 会把配置写到当前目录的 `.yunqiagent`",
            "主程序会把配置写到当前目录的 `.yunqiagent`",
            "两边可能不一致",
            "两边可能不是同一个地方",
        ] {
            assert!(
                !text.contains(stale),
                "{rel} 仍残留已修复的旧 Windows HOME/USERPROFILE 分叉描述 `{stale}`"
            );
        }
        assert!(
            text.contains("HOME") && text.contains("USERPROFILE"),
            "{rel} 必须说明统一的 HOME → USERPROFILE 配置目录回退顺序"
        );
    }

    // 2) 发布文档与运维状态必须诚实标注 Windows 为实验性支持及已知边界
    for rel in [
        "packaging/RELEASE-NOTES.md",
        "packaging/PACK-README.md",
        "docs/first-usable.md",
        "docs/rd-status.md",
        "docs/upgrade-ledger.md",
    ] {
        let text = read_repo_file(rel);
        assert!(
            text.contains("Windows") && text.contains("实验性"),
            "{rel} 必须明确标注 Windows 在 3.0.0 为实验性支持"
        );
    }
}
