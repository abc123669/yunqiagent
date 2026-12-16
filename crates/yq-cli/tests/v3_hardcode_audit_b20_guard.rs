// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B20 硬编码审计与低风险配置收口守门测试。
//!
//! 覆盖：
//! 1. `docs/HARDCODE-AUDIT.md` 审计交付物完整性；
//! 2. 运维脚本与编排文件（HC-12）去硬编码与 `${VAR:-default}` 参数化；
//! 3. 老配置文件向后兼容 + 新增 `#[serde(default)]` 配置字段真实解析/生效验证（HC-01 ~ HC-11）。

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn b20_audit_doc_exists_and_categorizes_all_risk_levels() {
    let root = repo_root();
    let doc = std::fs::read_to_string(root.join("docs/HARDCODE-AUDIT.md"))
        .expect("docs/HARDCODE-AUDIT.md 必须存在");
    for needle in [
        "本批低风险收口项",
        "高风险硬编码项",
        "中风险硬编码项",
        "边界项 / 建议观察清单",
        "已审查并排除的合理常量",
        "HC-01",
        "HC-12",
        "HR-01",
        "MR-01",
        "SG-01",
    ] {
        assert!(doc.contains(needle), "审计文档缺少关键段落或条目: {needle}");
    }
}

#[test]
fn b20_hc12_ops_and_scripts_remove_machine_specific_hardcoding() {
    let root = repo_root();

    // 1) docker-compose.yml: healthcheck 跟随 POSTGRES_USER / POSTGRES_DB，且参数化常用项，无旧盘路径
    let compose = std::fs::read_to_string(root.join("docker-compose.yml")).unwrap();
    assert!(
        !compose.contains("pg_isready -U yunqi -d yunqiagent"),
        "docker-compose.yml healthcheck 不得写死 -U yunqi -d yunqiagent"
    );
    assert!(
        compose.contains("$$POSTGRES_USER") && compose.contains("$$POSTGRES_DB"),
        "docker-compose.yml healthcheck 必须使用 $$POSTGRES_USER 与 $$POSTGRES_DB"
    );
    assert!(
        compose.contains("${PGVECTOR_IMAGE:-pgvector/pgvector:pg17}")
            && compose.contains("${PG_CONTAINER_NAME:-yunqiagent-pg}")
            && compose.contains("${POSTGRES_PORT:-5432}")
            && compose.contains("${PGDATA_DIR:-./pgdata}"),
        "docker-compose.yml 镜像/容器名/端口/数据卷必须支持带默认值的变量覆盖"
    );
    assert!(
        !compose.contains("/mnt/kingston-data"),
        "docker-compose.yml 不得残留开发机私有路径 /mnt/kingston-data"
    );

    // 2) quickstart.sh & quickstart.ps1: 容器/镜像/卷/库用户/库名均可覆盖
    let qs_sh = std::fs::read_to_string(root.join("scripts/quickstart.sh")).unwrap();
    for needle in [
        "YQ_PG_CONTAINER:-yunqiagent-pg",
        "YQ_PG_IMAGE:-pgvector/pgvector:pg17",
        "YQ_PG_VOLUME:-yunqiagent-pgdata",
        "POSTGRES_USER:-yunqi",
        "POSTGRES_DB:-yunqiagent",
    ] {
        assert!(
            qs_sh.contains(needle),
            "scripts/quickstart.sh 缺少参数化: {needle}"
        );
    }
    let qs_ps1 = std::fs::read_to_string(root.join("scripts/quickstart.ps1")).unwrap();
    for needle in [
        "YQ_PG_CONTAINER",
        "YQ_PG_IMAGE",
        "YQ_PG_VOLUME",
        "POSTGRES_USER",
        "POSTGRES_DB",
    ] {
        assert!(
            qs_ps1.contains(needle),
            "scripts/quickstart.ps1 缺少参数化: {needle}"
        );
    }

    // 3) package-first-usable.sh & release-packs.yml: 默认版本号自动读取 Cargo.toml，不写死 3.0.0
    let pkg = std::fs::read_to_string(root.join("scripts/package-first-usable.sh")).unwrap();
    assert!(
        !pkg.contains(r#"VERSION="${PACK_VERSION:-3.0.0}""#),
        "scripts/package-first-usable.sh 不得写死默认版本 3.0.0"
    );
    let wf = std::fs::read_to_string(root.join(".github/workflows/release-packs.yml")).unwrap();
    assert!(
        !wf.contains("|| '3.0.0'"),
        ".github/workflows/release-packs.yml 不得写死回退版本 '3.0.0'"
    );

    // 4) verify_phase1.sh: 清除旧开发机私有挂载、代理与私网 IP
    let vp1 = std::fs::read_to_string(root.join("verify_phase1.sh")).unwrap();
    for forbidden in ["/mnt/kingston-data", "127.0.0.1:10810", "192.168.0.99"] {
        assert!(
            !vp1.contains(forbidden),
            "verify_phase1.sh 不得包含私有环境硬编码: {forbidden}"
        );
    }
}

#[test]
fn b20_hc01_to_hc08_llm_and_life_configs_are_backward_compatible_and_effective() {
    // 1) yq-llm: 老 TOML 解析兼容 + 新字段生效（含 >4 张视觉图片上限生效）
    let legacy_llm = r#"
base_url = "http://127.0.0.1:3000/v1"
api_key = "test-key"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
    let parsed_legacy: yq_llm::LlmConfig =
        toml::from_str(legacy_llm).expect("老 LlmConfig TOML 必须解析通过");
    assert_eq!(parsed_legacy.timeout_secs, 120);

    let extended_llm = r#"
base_url = "http://127.0.0.1:3000/v1"
api_key = "test-key"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 300
connect_timeout_secs = 12
max_attempts = 5
backoff_base_ms = 250
max_retry_delay_secs = 45
max_vision_images = 6
vision_detail = "low"
vision_enabled = true
"#;
    let parsed_ext: yq_llm::LlmConfig =
        toml::from_str(extended_llm).expect("带新字段的 LlmConfig 必须解析通过");
    let re_serialized = toml::to_string(&parsed_ext).expect("LlmConfig 必须可序列化");
    for field in [
        "connect_timeout_secs = 12",
        "max_attempts = 5",
        "backoff_base_ms = 250",
        "max_retry_delay_secs = 45",
        "max_vision_images = 6",
        r#"vision_detail = "low""#,
    ] {
        assert!(
            re_serialized.contains(field),
            "LlmConfig 新增字段未生效或丢失: {field}\n实际:\n{re_serialized}"
        );
    }

    // 验证多模态组装确实按 max_vision_images=6 放行 6 张图（不再写死 .take(4)）
    let persona = yq_core::persona::Persona::default();
    let prefix = yq_core::prompt::StaticPrefix::build("sys", "", &persona, "rules");
    let images: Vec<yq_core::message::ImageAttachment> = (0..6)
        .map(|i| {
            yq_core::message::ImageAttachment::from_url(format!("https://example.com/{i}.png"))
                .expect("valid url")
        })
        .collect();
    let history = vec![yq_core::message::Message::user_with_images("看图", images)];
    let assembled = yq_llm::assemble::build_chat_request_with_context(
        &prefix,
        &[],
        None,
        &history,
        "",
        &parsed_ext,
        false,
        Vec::new(),
    );
    let user_msg = &assembled.request.messages[1];
    assert_eq!(
        user_msg.image_urls.len(),
        6,
        "LlmConfig.max_vision_images = 6 必须生效，不能被写死为 4"
    );

    // 2) yq-life: 老配置兼容 + 新标量字段生效且位于子表之前（TOML 0.8 可无损序列化）
    let legacy_life = yq_life::LifeConfig::parse_toml_str("[llm]\nmodel = \"x\"\n");
    assert!(!legacy_life.enabled);

    let extended_life_toml = r#"
[life]
enabled = true
fail_backoff_after = 7
seed_urls = ["https://docs.example.internal/news"]
poll_interval_secs = 15
outbox_stale_secs = 1800
outbox_local_batch = 12
consolidation_interval_hours = 24
alert_threshold = 0.85
delegation_timeout_secs = 1200

[life.caps]
wakes = 10
"#;
    let parsed_life = yq_life::LifeConfig::parse_toml_str(extended_life_toml);
    let life_str = toml::to_string(&parsed_life).expect("LifeConfig 含新标量字段必须可正常序列化");
    for field in [
        "fail_backoff_after = 7",
        "https://docs.example.internal/news",
        "poll_interval_secs = 15",
        "outbox_stale_secs = 1800",
        "outbox_local_batch = 12",
        "consolidation_interval_hours = 24",
        "alert_threshold = 0.85",
        "delegation_timeout_secs = 1200",
    ] {
        assert!(
            life_str.contains(field),
            "LifeConfig 新增字段未生效: {field}\n实际:\n{life_str}"
        );
    }
}

#[test]
fn b20_hc09_to_hc11_source_contracts_remove_hardcoded_bugs() {
    let root = repo_root();

    // HC-09: yq-tui 不再在 UI 与事件提交中写死 "云栖"
    let tui_app = std::fs::read_to_string(root.join("crates/yq-tui/src/app.rs")).unwrap();
    assert!(
        tui_app.contains("assistant_name"),
        "yq-tui AppState 必须支持可配置 assistant_name"
    );

    // HC-10: FetchTool 构造器向外部公开 & ops.rs 不再写死 "超出 6 小时窗口"
    let fetch_src =
        std::fs::read_to_string(root.join("crates/yq-core/src/tools/fetch.rs")).unwrap();
    assert!(
        fetch_src.contains("pub fn with_max_body_bytes")
            && fetch_src.contains("pub fn with_max_cache_entries"),
        "FetchTool::with_max_body_bytes / with_max_cache_entries 必须为 pub fn"
    );
    let ops_src = std::fs::read_to_string(root.join("crates/yq-core/src/ops.rs")).unwrap();
    assert!(
        !ops_src.contains("超出 6 小时窗口"),
        "yq-core ops.rs 不得写死 '超出 6 小时窗口'，应按 config.window 动态渲染"
    );

    // HC-11: yq-worker 修正 Windows 双反斜杠 Bug、Hermes 凭据探测尊重 HERMES_HOME、capture_snapshot 不写死 codex_cli
    let worker_cfg = std::fs::read_to_string(root.join("crates/yq-worker/src/config.rs")).unwrap();
    assert!(
        !worker_cfg.contains(r#"r"C:\\Program Files"#),
        "yq-worker default_git_path 存在 raw string 双反斜杠 Bug，必须修复"
    );
    for field in [
        "pub worktree_timeout_secs: u64",
        "pub default_task_timeout_secs: u64",
        "pub claude_max_turns: u32",
        "pub hermes_max_turns: u32",
        "pub codex_sandbox_mode: String",
        "pub command_timeout_secs: u64",
        "pub max_output_bytes: usize",
    ] {
        assert!(
            worker_cfg.contains(field),
            "yq-worker WorkerConfig/VerificationPolicy 缺少新增配置字段: {field}"
        );
    }
    let worker_runner =
        std::fs::read_to_string(root.join("crates/yq-worker/src/runner.rs")).unwrap();
    assert!(
        !worker_runner.contains(r#"kind: "codex_cli".into()"#),
        "yq-worker capture_snapshot 不得对所有执行器写死 kind: codex_cli"
    );
    let worker_main = std::fs::read_to_string(root.join("crates/yq-worker/src/main.rs")).unwrap();
    let hermes_fn = worker_main
        .split("fn hermes_local_credentials_present")
        .nth(1)
        .expect("hermes_local_credentials_present");
    assert!(
        hermes_fn[..hermes_fn.len().min(600)].contains("HERMES_HOME"),
        "hermes_local_credentials_present 必须尊重 HERMES_HOME / HERMES_CONFIG_DIR"
    );
}
