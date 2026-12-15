// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-10：验证 `yunqiagent-worker` 按统一 `HOME` → `USERPROFILE` 顺序解析默认配置路径
//! （包含 `HOME=""` 空白串回退与两者皆缺失时的 fail-closed 报错）。

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yq-worker-b7-{tag}-{}-{}",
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
fn worker_default_config_path_follows_unified_home_then_userprofile_fallback() {
    let root = unique_temp_dir("home-fallback");
    let cwd = root.join("cwd");
    let fake_profile = root.join("win-profile");
    let fake_home = root.join("explicit-home");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&fake_profile).unwrap();
    fs::create_dir_all(&fake_home).unwrap();

    let bin = env!("CARGO_BIN_EXE_yunqiagent-worker");
    let expected_profile_cfg = fake_profile.join(".yunqiagent").join("worker.toml");
    let expected_home_cfg = fake_home.join(".yunqiagent").join("worker.toml");

    // 1) HOME 未设置 + USERPROFILE 有值：定位 USERPROFILE/.yunqiagent/worker.toml
    let out_unset = Command::new(bin)
        .arg("run")
        .current_dir(&cwd)
        .env_remove("HOME")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent-worker without HOME");
    assert!(!out_unset.status.success());
    let stderr_unset = String::from_utf8_lossy(&out_unset.stderr);
    assert!(
        stderr_unset.contains(&expected_profile_cfg.display().to_string()),
        "HOME 未设置时 Worker 应回退 USERPROFILE，期望包含 `{}`，实际 stderr:\n{stderr_unset}",
        expected_profile_cfg.display()
    );

    // 2) HOME 为空串/空白 + USERPROFILE 有值：同样回退 USERPROFILE（旧实现会把空串当有效 HOME）
    let out_empty = Command::new(bin)
        .arg("run")
        .current_dir(&cwd)
        .env("HOME", "  ")
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent-worker with blank HOME");
    assert!(!out_empty.status.success());
    let stderr_empty = String::from_utf8_lossy(&out_empty.stderr);
    assert!(
        stderr_empty.contains(&expected_profile_cfg.display().to_string()),
        "HOME 为空白时 Worker 必须回退 USERPROFILE，期望包含 `{}`，实际 stderr:\n{stderr_empty}",
        expected_profile_cfg.display()
    );

    // 3) HOME 与 USERPROFILE 同时存在：HOME 优先
    let out_both = Command::new(bin)
        .arg("run")
        .current_dir(&cwd)
        .env("HOME", &fake_home)
        .env("USERPROFILE", &fake_profile)
        .output()
        .expect("run yunqiagent-worker with both HOME and USERPROFILE");
    assert!(!out_both.status.success());
    let stderr_both = String::from_utf8_lossy(&out_both.stderr);
    assert!(
        stderr_both.contains(&expected_home_cfg.display().to_string()),
        "HOME 与 USERPROFILE 同时存在时 HOME 必须优先，期望包含 `{}`，实际 stderr:\n{stderr_both}",
        expected_home_cfg.display()
    );

    // 4) HOME 与 USERPROFILE 均缺失/为空：明确报错，不静默落盘到 cwd
    let out_none = Command::new(bin)
        .arg("run")
        .current_dir(&cwd)
        .env("HOME", "")
        .env_remove("USERPROFILE")
        .output()
        .expect("run yunqiagent-worker without HOME or USERPROFILE");
    assert!(!out_none.status.success());
    let stderr_none = String::from_utf8_lossy(&out_none.stderr);
    assert!(
        stderr_none.contains("home directory"),
        "两者皆缺时应报 home directory 解析错误，实际 stderr:\n{stderr_none}"
    );

    let _ = fs::remove_dir_all(&root);
}
