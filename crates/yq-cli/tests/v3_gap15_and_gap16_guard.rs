// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-15（性能基线采集）与 GAP-16（中文检索评估与 zhparser/pg_trgm 口径）自动化守门测试。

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
fn perf_baseline_script_exists_and_passes_self_test() {
    let script = repo_root().join("scripts/perf_baseline.py");
    assert!(
        script.is_file(),
        "GAP-15 可复现性能采集脚本必须存在: {}",
        script.display()
    );

    let out = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("python3 必须可执行 scripts/perf_baseline.py");

    assert!(
        out.status.success(),
        "scripts/perf_baseline.py --self-test 必须通过，stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--self-test 输出必须是合法 JSON: {e}\nstdout:\n{stdout}"));
    let comp = parsed
        .get("spec17_comparison")
        .and_then(|v| v.as_array())
        .expect("输出 JSON 必须包含 spec17_comparison 数组");

    let metrics: Vec<&str> = comp
        .iter()
        .filter_map(|item| item.get("metric").and_then(|m| m.as_str()))
        .collect();
    for required in [
        "startup_ms",
        "idle_rss_mb",
        "loaded_rss_mb",
        "retrieval_p99_ms",
        "prefix_cache_hit_rate",
    ] {
        assert!(
            metrics.contains(&required),
            "spec17_comparison 必须包含指标 {required}，实得: {metrics:?}"
        );
    }
}

#[test]
fn zh_retrieval_eval_script_and_doc_exist_and_pass_self_test() {
    let root = repo_root();
    let script = root.join("scripts/zh_retrieval_eval.py");
    let doc = root.join("docs/chinese-retrieval-eval.md");

    assert!(
        script.is_file(),
        "GAP-16 中文检索评测脚本必须存在: {}",
        script.display()
    );
    assert!(
        doc.is_file(),
        "GAP-16 中文检索取舍评估文档必须存在: {}",
        doc.display()
    );

    let doc_text = std::fs::read_to_string(&doc).expect("读取 chinese-retrieval-eval.md");
    for keyword in ["zhparser", "pg_trgm", "RRF", "pgvector", "Recall@"] {
        assert!(
            doc_text.contains(keyword),
            "docs/chinese-retrieval-eval.md 必须涵盖 {keyword}"
        );
    }

    let out = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("python3 必须可执行 scripts/zh_retrieval_eval.py");
    assert!(
        out.status.success(),
        "scripts/zh_retrieval_eval.py --self-test 必须通过，stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--self-test 输出必须是合法 JSON: {e}\nstdout:\n{stdout}"));
    let strategies = parsed
        .get("strategies")
        .and_then(|v| v.as_object())
        .expect("输出 JSON 必须包含 strategies 对象");
    for required in ["fts_simple", "keyword_bigram", "vector_only", "hybrid_rrf"] {
        assert!(
            strategies.contains_key(required),
            "strategies 必须包含对比基线 {required}，实得: {:?}",
            strategies.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn search_rs_clears_misleading_stage4_todo_and_inaccurate_pg_trgm_claim() {
    let search_rs = repo_root().join("crates/yq-memory/src/search.rs");
    let text = std::fs::read_to_string(&search_rs).expect("读取 search.rs");

    assert!(
        !text.contains("TODO(阶段四)"),
        "GAP-16 收口后 crates/yq-memory/src/search.rs 不应再残留误导性 TODO(阶段四)"
    );
    assert!(
        !text.contains("官方 pgvector 镜像不含 zhparser / pg_trgm"),
        "search.rs 不应继续声称官方 pgvector 镜像不含 pg_trgm（pg_trgm 为 PG 内置 contrib 扩展）"
    );
}

#[test]
fn sysmon_uses_proc_status_for_page_size_independent_rss() {
    let sysmon_rs = repo_root().join("crates/yq-cli/src/sysmon.rs");
    let text = std::fs::read_to_string(&sysmon_rs).expect("读取 sysmon.rs");
    assert!(
        text.contains("/proc/self/status") && text.contains("VmRSS:"),
        "sysmon.rs 应优先从 /proc/self/status 读取 VmRSS（兼容 aarch64 16KB/64KB 页大小）"
    );
}
