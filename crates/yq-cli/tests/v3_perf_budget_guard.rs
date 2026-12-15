// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B15 产品化·性能预算实测（P-4）自动化守门测试。
//!
//! 守门目标：
//! 1. `scripts/perf_baseline.py` 具备完整的 SPEC §17 采集与对比能力：
//!    启动耗时、空闲/负载 RSS（含 FD/线程/HTTP 状态码）、记忆检索延迟分布（含 P90 与直方图）、
//!    心跳调度精度、端到端多轮前缀 LCP 缓存命中率统计与超标项根因/建议输出，且通过离线 `--self-test`；
//! 2. `crates/yq-memory/examples/perf_retrieval_bench.rs` 支持完整延迟分布（`p90_ms` + `histogram_ms`）、
//!    真实 PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` 与分 CTE 拆解（含外层过滤 HNSW A/B 实测），
//!    同时保留隔离回环测试库安全守门；
//! 3. `crates/yq-heartbeat/examples/perf_heartbeat_jitter.rs` 基于真实 `yq_heartbeat::spawn`
//!    实测心跳调度精度（对照 SPEC §17 `±1s`），且使用临时目录绝不触碰 `~/.yunqiagent/`；
//! 4. `docs/release-criteria.md` 与 `docs/rd-status.md` 索引 B15 实证并保持 `P-4.3`（外网真实 Provider）诚实未勾选。

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn perf_baseline_script_supports_b15_distribution_e2e_cache_heartbeat_and_over_budget_findings() {
    let script = repo_root().join("scripts/perf_baseline.py");
    assert!(
        script.is_file(),
        "性能采集脚本必须存在: {}",
        script.display()
    );

    // 1) CLI 参数覆盖检查
    let help = Command::new("python3")
        .arg(&script)
        .arg("--help")
        .output()
        .expect("run perf_baseline.py --help");
    assert!(help.status.success(), "--help 必须退出 0");
    let help_text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--e2e-cache-turns",
        "--heartbeat-ticks",
        "--heartbeat-interval-ms",
    ] {
        assert!(
            help_text.contains(flag),
            "scripts/perf_baseline.py --help 缺少 B15 必需参数 `{flag}`，实际：\n{help_text}"
        );
    }

    // 2) 离线 --self-test 输出结构检查
    let out = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("run perf_baseline.py --self-test");
    assert!(
        out.status.success(),
        "scripts/perf_baseline.py --self-test 必须通过，stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--self-test 输出必须是合法 JSON: {e}\nstdout:\n{stdout}"));

    // 校验 SPEC §17 对比表含心跳调度精度与全部预算项
    let comp = parsed
        .get("spec17_comparison")
        .and_then(|v| v.as_array())
        .expect("必须包含 spec17_comparison 数组");
    let metrics: Vec<&str> = comp
        .iter()
        .filter_map(|item| item.get("metric").and_then(|m| m.as_str()))
        .collect();
    for required in [
        "startup_ms",
        "idle_rss_mb",
        "loaded_rss_mb",
        "pg_rss_mb",
        "retrieval_p99_ms",
        "msg_proc_p99_ms",
        "heartbeat_jitter_ms",
        "prefix_cache_hit_rate",
    ] {
        assert!(
            metrics.contains(&required),
            "spec17_comparison 必须覆盖 `{required}`，实得: {metrics:?}"
        );
    }

    // 校验延迟分布（p90_ms + histogram_ms）
    let http_lat = parsed
        .pointer("/gateway/http_handler_latency_excluding_llm")
        .expect("必须包含 gateway.http_handler_latency_excluding_llm");
    for field in ["p50_ms", "p90_ms", "p95_ms", "p99_ms", "histogram_ms"] {
        assert!(
            http_lat.get(field).is_some(),
            "延迟分布统计必须包含 `{field}`，实得: {http_lat}"
        );
    }

    // 校验网关空闲/负载资源采样字段（含 FD、线程与 HTTP 状态码/错误计数）
    let loaded = parsed
        .pointer("/gateway/loaded_rss_mb")
        .expect("必须包含 gateway.loaded_rss_mb");
    for field in ["max_mb", "peak_hwm_mb", "fd_max", "threads_max"] {
        assert!(
            loaded.get(field).is_some(),
            "gateway.loaded_rss_mb 必须包含 `{field}`，实得: {loaded}"
        );
    }
    let http_summary = parsed
        .pointer("/gateway/http_status_summary")
        .expect("必须包含 gateway.http_status_summary");
    assert!(
        http_summary.get("error_count").is_some() && http_summary.get("status_codes").is_some(),
        "gateway.http_status_summary 必须包含 error_count 与 status_codes，实得: {http_summary}"
    );

    // 校验端到端 LCP 缓存命中率自检段与超标根因/建议输出段
    let e2e_cache = parsed
        .get("e2e_cache_self_test")
        .expect("必须包含 e2e_cache_self_test 自检字段");
    assert!(
        e2e_cache.get("warm_turns_hit_rate").is_some()
            && e2e_cache.get("system_prefix_stable").is_some(),
        "e2e_cache_self_test 必须包含 warm_turns_hit_rate 与 system_prefix_stable，实得: {e2e_cache}"
    );

    let findings = parsed
        .get("over_budget_findings")
        .and_then(|v| v.as_array())
        .expect("必须包含 over_budget_findings 数组（超标项原因与改进建议）");
    assert!(
        !findings.is_empty(),
        "self-test 示例需覆盖至少一条超标诊断条目以验证 over_budget_findings 生成逻辑"
    );
    for item in findings {
        for key in [
            "metric",
            "budget",
            "measured",
            "root_cause",
            "recommendation",
        ] {
            assert!(
                item.get(key)
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty()),
                "over_budget_findings 条目缺少非空字段 `{key}`，实得: {item}"
            );
        }
    }
}

#[test]
fn perf_retrieval_bench_provides_p90_histogram_explain_analyze_and_keeps_safety_guard() {
    let bench = repo_root().join("crates/yq-memory/examples/perf_retrieval_bench.rs");
    let text = std::fs::read_to_string(&bench)
        .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", bench.display()));

    for required in [
        "ensure_disposable_loopback_db",
        "p90_ms",
        "histogram_ms",
        "EXPLAIN (ANALYZE, BUFFERS",
        "vec_current",
        "vec_outer_filtered_hnsw_ab",
        "subwin",
    ] {
        assert!(
            text.contains(required),
            "perf_retrieval_bench.rs 必须包含 `{required}` 以支持分布统计与实证根因分析"
        );
    }
}

#[test]
fn perf_heartbeat_jitter_example_exists_and_isolates_from_user_home() {
    let example = repo_root().join("crates/yq-heartbeat/examples/perf_heartbeat_jitter.rs");
    assert!(
        example.is_file(),
        "心跳调度精度实测示例必须存在: {}",
        example.display()
    );
    let text = std::fs::read_to_string(&example).expect("读取 perf_heartbeat_jitter.rs");
    for required in [
        "yq_heartbeat::spawn",
        "HeartbeatConfig",
        "temp_dir",
        "jitter_ms",
        "within_1s_budget",
    ] {
        assert!(
            text.contains(required),
            "perf_heartbeat_jitter.rs 必须包含 `{required}`"
        );
    }
    assert!(
        !text.contains("/.yunqiagent"),
        "perf_heartbeat_jitter.rs 绝不可直接读写 ~/.yunqiagent"
    );
}

#[test]
fn b15_docs_record_real_perf_budget_report_and_keep_live_provider_honestly_unchecked() {
    let root = repo_root();
    let criteria =
        std::fs::read_to_string(root.join("docs/release-criteria.md")).expect("release-criteria");
    let rd = std::fs::read_to_string(root.join("docs/rd-status.md")).expect("rd-status");

    assert!(
        criteria.contains("V3-B15-REPORT.md"),
        "docs/release-criteria.md 必须索引 V3-B15-REPORT.md 实测报告"
    );
    assert!(
        rd.contains("V3-B15-REPORT.md"),
        "docs/rd-status.md 必须索引 V3-B15-REPORT.md 实测报告"
    );

    let p43_line = criteria
        .lines()
        .find(|l| l.contains("P-4.3") && l.trim_start().starts_with("- ["))
        .expect("docs/release-criteria.md 必须包含 P-4.3 复选框");
    assert!(
        p43_line.trim_start().starts_with("- [ ]"),
        "外网真实 Provider 缓存命中率 P-4.3 必须保持 `- [ ]`，实际: {p43_line}"
    );
}

#[test]
fn gateway_wires_usage_recorder_when_usage_enabled() {
    let gw = std::fs::read_to_string(repo_root().join("crates/yq-cli/src/gateway.rs"))
        .expect("读取 gateway.rs");
    assert!(
        gw.contains("usage_enabled()")
            && gw.contains("set_usage_recorder")
            && gw.contains("make_companion_recorder"),
        "gateway.rs 必须在 usage_enabled() 为真时接入 make_companion_recorder，否则 `yunqiagent usage` 无法观测网关缓存命中率"
    );
}
