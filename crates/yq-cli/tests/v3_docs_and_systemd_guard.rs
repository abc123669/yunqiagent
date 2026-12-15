// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-08 文档一致性守门与 GAP-11 systemd 模板/安装脚本防误执行回归测试。
//!
//! 守门目标：
//! 1. `systemd/install-official.sh` 必须默认 fail-closed，未传 `--i-understand-override`
//!    时明确报错拒绝且不触碰系统目录；支持 `--help`、`--dry-run` 与全路径参数化安装。
//! 2. `systemd/` 下须齐备 3.0 标准 unit 模板（含 `yunqiagent-gateway.service` 与
//!    `yunqiagent-worker.service`），无旧主机私有硬编码（`/mnt/kingston-data`、
//!    `192.168.0.99`、`User=yq`、`/home/yq`），具备重启熔断与最小权限加固，
//!    并与 `docs/deploy-runbook.md` 对齐。
//! 3. `README.md`、`docs/first-usable.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md`、
//!    `docs/quickstart.md` 的版本号、工具链、迁移数与 `gateway`/`vision`/`remote_auth`/
//!    `compaction` 入口与 3.0.0 源码完全对齐，且保留诚实边界声明。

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

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn workspace_version() -> String {
    let cargo_toml = read_repo_file("Cargo.toml");
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let v = val.trim().trim_matches('"');
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    panic!("workspace version not found in Cargo.toml");
}

fn toolchain_channel() -> String {
    let toolchain = read_repo_file("rust-toolchain.toml");
    for line in toolchain.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("channel") {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let v = val.trim().trim_matches('"');
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    panic!("toolchain channel not found in rust-toolchain.toml");
}

fn migration_count() -> usize {
    let dir = repo_root().join("crates/yq-db/migrations");
    fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "sql")
        })
        .count()
}

#[test]
fn systemd_templates_are_complete_parameterized_hardened_and_runbook_aligned() {
    let root = repo_root();
    let required_units = [
        "systemd/yunqiagent.service",
        "systemd/yunqiagent-official.service",
        "systemd/yunqiagent-kenkin.service",
        "systemd/yunqiagent-gateway.service",
        "systemd/yunqiagent-worker.service",
    ];

    // 禁止残留旧主机私有路径、内网 IP 与旧用户名硬编码
    let forbidden_host_literals = [
        "/mnt/kingston-data",
        "192.168.0.99",
        "User=yq",
        "Group=yq",
        "/home/yq",
    ];

    for rel in required_units {
        let path = root.join(rel);
        assert!(path.is_file(), "缺少 3.0 标准 systemd 模板: {rel}");
        let content = read_repo_file(rel);
        for bad in forbidden_host_literals {
            assert!(
                !content.contains(bad),
                "{rel} 仍包含旧主机硬编码 `{bad}`，必须参数化清理"
            );
        }
        assert!(
            content.contains("StartLimitIntervalSec=") && content.contains("StartLimitBurst="),
            "{rel} 缺少重启熔断配置（StartLimitIntervalSec / StartLimitBurst）"
        );
        assert!(
            content.contains("NoNewPrivileges=true"),
            "{rel} 缺少最小权限基础加固 NoNewPrivileges=true"
        );
    }

    // 系统级服务（含 gateway）须具备完整沙箱硬化指令与最小权限说明
    for rel in [
        "systemd/yunqiagent.service",
        "systemd/yunqiagent-official.service",
        "systemd/yunqiagent-kenkin.service",
        "systemd/yunqiagent-gateway.service",
    ] {
        let content = read_repo_file(rel);
        for directive in [
            "PrivateTmp=true",
            "ProtectSystem=",
            "ProtectKernelTunables=true",
            "ProtectKernelModules=true",
            "ProtectControlGroups=true",
            "RestrictSUIDSGID=true",
            "EnvironmentFile=",
        ] {
            assert!(
                content.contains(directive),
                "{rel} 缺少安全/环境指令 `{directive}`"
            );
        }
    }

    // gateway 模板必须默认监听回环并提醒非回环需配置鉴权令牌
    let gateway_unit = read_repo_file("systemd/yunqiagent-gateway.service");
    assert!(
        gateway_unit.contains("gateway") && gateway_unit.contains("127.0.0.1:7430"),
        "yunqiagent-gateway.service 须使用 `gateway` 子命令并默认监听 127.0.0.1:7430"
    );
    assert!(
        gateway_unit.contains("YQ_GATEWAY_TOKEN"),
        "yunqiagent-gateway.service 须说明非回环场景的 YQ_GATEWAY_TOKEN 强鉴权要求"
    );
    assert!(
        gateway_unit.contains("ProtectSystem=strict"),
        "yunqiagent-gateway.service 须默认启用 ProtectSystem=strict 最小权限"
    );

    // worker 模板须对齐 deploy-runbook 的用户级服务约定（yunqiagent-worker run）
    let worker_unit = read_repo_file("systemd/yunqiagent-worker.service");
    assert!(
        worker_unit.contains("yunqiagent-worker run"),
        "yunqiagent-worker.service 须调用 `yunqiagent-worker run`"
    );
    assert!(
        worker_unit.contains("KillMode=control-group"),
        "yunqiagent-worker.service 须设置 KillMode=control-group 以配合进程树回收"
    );

    // install-official.sh 源码本身不能硬编码旧主机路径，且须包含确认开关
    let installer = read_repo_file("systemd/install-official.sh");
    for bad in ["/mnt/kingston-data", "192.168.0.99"] {
        assert!(
            !installer.contains(bad),
            "systemd/install-official.sh 仍硬编码旧主机路径 `{bad}`"
        );
    }
    assert!(
        installer.contains("--i-understand-override"),
        "systemd/install-official.sh 缺少显式确认开关 --i-understand-override"
    );

    // deploy-runbook.md 须与新增模板和确认开关对齐
    let runbook = read_repo_file("docs/deploy-runbook.md");
    for expected in [
        "yunqiagent-gateway.service",
        "yunqiagent-worker.service",
        "--i-understand-override",
    ] {
        assert!(
            runbook.contains(expected),
            "docs/deploy-runbook.md 未与 systemd 3.0 模板对齐，缺少 `{expected}`"
        );
    }
}

#[cfg(unix)]
#[test]
fn install_official_script_requires_confirm_flag_and_supports_dry_run_and_parameterized_install() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let root = repo_root();
    let script = root.join("systemd/install-official.sh");
    let unique = format!(
        "yq-b5-install-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    );
    let tmp = std::env::temp_dir().join(unique);
    let mock_bin = tmp.join("mock-bin");
    let src_dir = tmp.join("src");
    let dst_bin_dir = tmp.join("dst-bin");
    let dst_unit_dir = tmp.join("dst-unit");
    let backup_dir = tmp.join("backup");
    fs::create_dir_all(&mock_bin).unwrap();
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_bin_dir).unwrap();
    fs::create_dir_all(&dst_unit_dir).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();

    // 构造隔离的 mock systemctl（记录调用参数，绝不触碰宿主机 systemd）
    let systemctl_log = tmp.join("systemctl.log");
    let mock_systemctl = mock_bin.join("systemctl");
    fs::write(
        &mock_systemctl,
        format!(
            "#!/usr/bin/env bash\necho \"$*\" >> \"{}\"\nexit 0\n",
            systemctl_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_systemctl, fs::Permissions::from_mode(0o755)).unwrap();

    // 伪造 release 二进制（仅测试 install 复制与权限）
    let fake_bin = src_dir.join("yunqiagent");
    fs::write(
        &fake_bin,
        "#!/usr/bin/env bash\necho fake-yunqiagent-3.0.0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let safe_path = format!(
        "{}:{}",
        mock_bin.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())
    );

    // 1) 裸执行（无 --i-understand-override）必须 fail-closed 拒绝，且不调用 systemctl
    let refuse = Command::new("bash")
        .arg(&script)
        .env("PATH", &safe_path)
        .output()
        .expect("run install-official.sh without confirm");
    assert!(
        !refuse.status.success(),
        "未传 --i-understand-override 时 install-official.sh 必须失败退出"
    );
    let refuse_msg = format!(
        "{}\n{}",
        String::from_utf8_lossy(&refuse.stdout),
        String::from_utf8_lossy(&refuse.stderr)
    );
    assert!(
        refuse_msg.contains("--i-understand-override"),
        "拒绝信息必须明确指引 --i-understand-override，实际输出：\n{refuse_msg}"
    );
    assert!(
        !systemctl_log.exists(),
        "未传确认开关时绝不能调用 systemctl"
    );

    // 2) --help 必须成功返回并展示参数化选项
    let help = Command::new("bash")
        .arg(&script)
        .arg("--help")
        .env("PATH", &safe_path)
        .output()
        .expect("run install-official.sh --help");
    assert!(help.status.success(), "--help 应退出 0");
    let help_out = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--i-understand-override",
        "--dry-run",
        "--bin-src",
        "--bin-dst",
        "--unit-src",
        "--unit-dst",
    ] {
        assert!(help_out.contains(flag), "--help 缺少选项 `{flag}`");
    }

    // 3) --dry-run 在参数化路径下必须退出 0，且不写目标文件、不调 systemctl
    let target_bin = dst_bin_dir.join("yunqiagent");
    let target_unit = dst_unit_dir.join("yunqiagent-gateway.service");
    let dry = Command::new("bash")
        .arg(&script)
        .args([
            "--dry-run",
            "--unit-name",
            "yunqiagent-gateway.service",
            "--bin-src",
            fake_bin.to_str().unwrap(),
            "--bin-dst",
            target_bin.to_str().unwrap(),
            "--unit-src",
            root.join("systemd/yunqiagent-gateway.service")
                .to_str()
                .unwrap(),
            "--unit-dst",
            target_unit.to_str().unwrap(),
            "--service-user",
            "ciuser",
            "--service-group",
            "cigroup",
            "--home-dir",
            "/srv/ciuser",
            "--workspace-dir",
            "/srv/ciuser/workspace",
            "--status-wait",
            "0",
        ])
        .env("PATH", &safe_path)
        .output()
        .expect("run install-official.sh --dry-run");
    assert!(
        dry.status.success(),
        "--dry-run 应退出 0，stderr:\n{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!target_bin.exists(), "--dry-run 不得写入目标二进制");
    assert!(!target_unit.exists(), "--dry-run 不得写入目标 unit");
    assert!(!systemctl_log.exists(), "--dry-run 不得调用 systemctl");

    // 3b) 缺少必填占位符参数时，必须 fail-closed 拒绝渲染/安装
    let missing_placeholder = Command::new("bash")
        .arg(&script)
        .args([
            "--i-understand-override",
            "--unit-name",
            "yunqiagent-gateway.service",
            "--bin-src",
            fake_bin.to_str().unwrap(),
            "--bin-dst",
            target_bin.to_str().unwrap(),
            "--unit-src",
            root.join("systemd/yunqiagent-gateway.service")
                .to_str()
                .unwrap(),
            "--unit-dst",
            target_unit.to_str().unwrap(),
            "--status-wait",
            "0",
        ])
        .env("PATH", &safe_path)
        .output()
        .expect("run install-official.sh with missing placeholders");
    assert!(
        !missing_placeholder.status.success(),
        "未替换 @YQ_*@ 占位符时必须 fail-closed 拒绝安装"
    );
    assert!(!target_unit.exists(), "占位符校验失败后不得写入目标 unit");
    assert!(
        !systemctl_log.exists(),
        "占位符校验失败后不得调用 systemctl"
    );

    // 4) 携带 --i-understand-override + 参数化隔离路径执行真实安装（经 mock systemctl）
    fs::write(&target_unit, "# old unit backup check\n").unwrap();
    let apply = Command::new("bash")
        .arg(&script)
        .args([
            "--i-understand-override",
            "--unit-name",
            "yunqiagent-gateway.service",
            "--bin-src",
            fake_bin.to_str().unwrap(),
            "--bin-dst",
            target_bin.to_str().unwrap(),
            "--unit-src",
            root.join("systemd/yunqiagent-gateway.service")
                .to_str()
                .unwrap(),
            "--unit-dst",
            target_unit.to_str().unwrap(),
            "--backup-dir",
            backup_dir.to_str().unwrap(),
            "--service-user",
            "ciuser",
            "--service-group",
            "cigroup",
            "--home-dir",
            "/srv/ciuser",
            "--workspace-dir",
            "/srv/ciuser/workspace",
            "--status-wait",
            "0",
        ])
        .env("PATH", &safe_path)
        .output()
        .expect("run install-official.sh --i-understand-override");
    assert!(
        apply.status.success(),
        "带 --i-understand-override 的隔离安装应成功，stderr:\n{}\nstdout:\n{}",
        String::from_utf8_lossy(&apply.stderr),
        String::from_utf8_lossy(&apply.stdout)
    );
    assert!(target_bin.is_file(), "安装后应产出目标二进制");
    let rendered = fs::read_to_string(&target_unit).expect("read rendered unit");
    assert!(
        !rendered.contains("@YQ_"),
        "渲染后的 unit 不应残留任何 @YQ_* 占位符:\n{rendered}"
    );
    assert!(rendered.contains("User=ciuser"));
    assert!(rendered.contains("Group=cigroup"));
    assert!(rendered.contains("WorkingDirectory=/srv/ciuser"));
    assert!(rendered.contains(&format!("ExecStart={} gateway", target_bin.display())));

    // 确认覆盖前完成了备份
    let backup_entries: Vec<_> = fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        !backup_entries.is_empty(),
        "覆盖既有 unit 前必须在 --backup-dir 保留备份"
    );

    // 确认 mock systemctl 收到 daemon-reload / enable / restart
    let log_text = fs::read_to_string(&systemctl_log).expect("read mock systemctl log");
    assert!(
        log_text.contains("daemon-reload"),
        "缺少 daemon-reload: {log_text}"
    );
    assert!(
        log_text.contains("enable yunqiagent-gateway.service"),
        "缺少 enable: {log_text}"
    );
    assert!(
        log_text.contains("restart yunqiagent-gateway.service"),
        "缺少 restart: {log_text}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn readme_aligns_with_v3_version_counts_protocol_and_entries() {
    let ver = workspace_version();
    let toolchain = toolchain_channel();
    let readme = read_repo_file("README.md");

    for stale in [
        "Version-2.0--Dev",
        "Regression_Tests-873_Passed",
        "PostgreSQL_Tests-21_Passed",
        "Distributed_Protocol-V2",
        "v0.1.0-first-usable",
        "这不是 2.0 正式版",
    ] {
        assert!(
            !readme.contains(stale),
            "README.md 仍包含陈旧漂移文本 `{stale}`"
        );
    }

    for required in [
        ver.as_str(),
        toolchain.as_str(),
        "Protocol-V3",
        "yunqiagent gateway",
        "[vision]",
        "[remote_auth]",
        "[compaction]",
        "DIST-04",
    ] {
        assert!(
            readme.contains(required),
            "README.md 缺少与 3.0.0 源码对齐的关键项 `{required}`"
        );
    }
}

#[test]
fn first_usable_and_quickstart_align_with_v3_source_and_toolchain() {
    let ver = workspace_version();
    let toolchain = toolchain_channel();
    let mig_count = migration_count();

    let first_usable = read_repo_file("docs/first-usable.md");
    for stale in [
        "仓库里也没有对外的 HTTP API 服务",
        "仓库没有 `rust-toolchain` 文件",
        "工作区版本仍是 `0.1.0`",
        "v0.1.0-first-usable",
        "0.1.0-first-usable",
    ] {
        assert!(
            !first_usable.contains(stale),
            "docs/first-usable.md 仍包含与 3.0.0 源码矛盾的文本 `{stale}`"
        );
    }
    for required in [
        ver.as_str(),
        toolchain.as_str(),
        "rust-toolchain.toml",
        "yunqiagent gateway",
        "[vision]",
        "[remote_auth]",
        "[compaction]",
        "--i-understand-override",
    ] {
        assert!(
            first_usable.contains(required),
            "docs/first-usable.md 缺少 3.0.0 对齐项 `{required}`"
        );
    }

    let quickstart = read_repo_file("docs/quickstart.md");
    for stale in ["v0.1.0-first-usable", "0.1.0-first-usable"] {
        assert!(
            !quickstart.contains(stale),
            "docs/quickstart.md 仍包含陈旧版本号 `{stale}`"
        );
    }
    for required in [
        ver.as_str(),
        toolchain.as_str(),
        "rust-toolchain.toml",
        "yunqiagent gateway",
        "[vision]",
        "[remote_auth]",
        "[compaction]",
    ] {
        assert!(
            quickstart.contains(required),
            "docs/quickstart.md 缺少 3.0.0 对齐项 `{required}`"
        );
    }
    assert!(
        mig_count >= 29 && first_usable.contains("029"),
        "docs/first-usable.md 须体现当前最新迁移 029（共 {mig_count} 条）"
    );
}

#[test]
fn rd_status_and_upgrade_ledger_record_v3_baseline_migrations_and_honest_boundaries() {
    let ver = workspace_version();
    let toolchain = toolchain_channel();

    let rd_status = read_repo_file("docs/rd-status.md");
    assert!(
        !rd_status.starts_with("# YunqiAgent 2.0 研发状态"),
        "docs/rd-status.md 标题仍停留在 2.0"
    );
    for required in [
        ver.as_str(),
        toolchain.as_str(),
        "feat/v3.0",
        "024",
        "029",
        "yunqiagent gateway",
        "[vision]",
        "[remote_auth]",
        "[compaction]",
        "DIST-04",
        "未验收",
    ] {
        assert!(
            rd_status.contains(required),
            "docs/rd-status.md 缺少 3.0.0 对齐项 `{required}`"
        );
    }

    let ledger = read_repo_file("docs/upgrade-ledger.md");
    for required in [
        ver.as_str(),
        toolchain.as_str(),
        "028_partner_evolution.sql",
        "029_compaction_checkpoints.sql",
        "yunqiagent gateway",
        "[vision]",
        "[remote_auth]",
        "[compaction]",
        "40 / 40",
        "DIST-04",
    ] {
        assert!(
            ledger.contains(required),
            "docs/upgrade-ledger.md 缺少 3.0.0 升级记录与对齐项 `{required}`"
        );
    }
}
