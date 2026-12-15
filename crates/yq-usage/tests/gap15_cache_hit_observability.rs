// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-15 守门测试：Usage Center 缓存命中率可观测指标与「未知不伪造为 0」铁律。

use yq_usage::{UsageGroupTotals, UsageTotals, render_group_report, render_usage_report};

#[test]
fn usage_report_displays_cache_hit_rate_for_openai_and_anthropic_and_unknown() {
    // 1) OpenAI 兼容口径：input_tokens=prompt_tokens(含 cached_tokens)，cache_write=None
    let openai_totals = UsageTotals {
        record_count: Some(10),
        input_tokens: Some(100_000),
        output_tokens: Some(4_000),
        cache_read_tokens: Some(96_000),
        cache_write_tokens: None,
        total_tokens: Some(200_000),
        ..Default::default()
    };
    let report = render_usage_report("连续 10 轮", &openai_totals);
    assert!(
        report.contains("缓存命中率: 96.0%"),
        "Usage report 必须输出 OpenAI 口径缓存命中率 96.0%，实际:\n{report}"
    );

    // 2) Anthropic / Claude 口径：input(非缓存) + cache_read + cache_write 分离计账
    let claude_totals = UsageTotals {
        record_count: Some(2),
        input_tokens: Some(5_000),
        output_tokens: Some(900),
        cache_read_tokens: Some(30_000),
        cache_write_tokens: Some(8_000),
        total_tokens: Some(43_900),
        ..Default::default()
    };
    let claude_report = render_usage_report("Claude 会话", &claude_totals);
    // 30000 / (5000 + 30000 + 8000) = 69.767% -> 69.8%
    assert!(
        claude_report.contains("缓存命中率: 69.8%"),
        "Usage report 必须正确按分离口径计算 Claude 缓存命中率 69.8%，实际:\n{claude_report}"
    );

    // 3) 上游未上报缓存明细：必须显示「未知」，绝不可伪造为 0.0%
    let unknown_cache = UsageTotals {
        record_count: Some(3),
        input_tokens: Some(12_000),
        output_tokens: Some(800),
        cache_read_tokens: None,
        cache_write_tokens: None,
        total_tokens: Some(12_800),
        ..Default::default()
    };
    let unknown_report = render_usage_report("无缓存明细", &unknown_cache);
    assert!(
        unknown_report.contains("缓存命中率: 未知"),
        "缺少 cache_read_tokens 时必须渲染为「未知」，实际:\n{unknown_report}"
    );
    assert!(
        !unknown_report.contains("0.0%"),
        "未知缓存命中率绝不得伪造为 0.0%:\n{unknown_report}"
    );
}

#[test]
fn group_report_displays_per_model_cache_hit_rate() {
    let rows = vec![
        UsageGroupTotals {
            key: Some("deepseek-chat".to_string()),
            record_count: Some(10),
            input_tokens: Some(50_000),
            output_tokens: Some(2_000),
            cache_read_tokens: Some(48_000),
            cache_write_tokens: None,
            total_tokens: Some(100_000),
        },
        UsageGroupTotals {
            key: Some("provider-no-cache-meta".to_string()),
            record_count: Some(2),
            input_tokens: Some(4_000),
            output_tokens: Some(500),
            cache_read_tokens: None,
            cache_write_tokens: None,
            total_tokens: Some(4_500),
        },
    ];
    let text = render_group_report("近 30 天·按模型", &rows);
    assert!(
        text.contains("缓存命中 96.0%"),
        "分组报表必须展示有明细模型的缓存命中率，实际:\n{text}"
    );
    assert!(
        text.contains("缓存命中 未知"),
        "分组报表对缺明细模型必须展示「缓存命中 未知」，实际:\n{text}"
    );
}
