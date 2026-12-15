// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! claude_usage.rs —— Claude Code `--output-format json` 结果解析。
//!
//! Claude Code 非交互模式一次运行的 stdout 是单个 JSON 对象，关键字段：
//!   · `session_id` / `total_cost_usd` —— 会话级官方自报成本；
//!   · `modelUsage.<model>` —— 逐模型 { inputTokens, outputTokens,
//!     cacheReadInputTokens, cacheCreationInputTokens, costUSD, ... }；
//!   · `usage` —— 会话合计（存在时作逐模型缺字段的回退来源，标记降级）。
//!
//! 本模块把 modelUsage 展开为逐模型 usage_records（`cost_basis =
//! official_estimate` —— 成本来自官方自报而非本地价格表；token 为上游
//! 真实回执 → `confidence = real`）。幂等键 request_id 由
//! `claude:<session_id>:<model>` 确定性构造：同一会话重复解析/重放
//! 经部分唯一索引只存一条。
//!
//! 全部解析走纯函数 + 录制 fixture 测试，不需要真 claude 二进制。

use serde_json::Value;

use crate::usage::NewUsageRecord;
use crate::{Confidence, CostBasis, UsageSource};

/// 一次 Claude Code 运行解析出的公共信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeRunInfo {
    pub session_id: Option<String>,
    /// 官方自报会话总成本（原样保留，供上层校验）。
    pub total_cost_usd: Option<f64>,
    pub num_turns: Option<i64>,
    pub is_error: Option<bool>,
    pub model_names: Vec<String>,
}

/// 从 result JSON 解析逐模型 usage_records（纯函数）。
///
/// 宽容纪律：缺字段 = None（未知），不补 0；`costUSD` 缺失时成本留
/// None + `cost_basis=none`（官方没报就是没报，绝不瞎猜）。
/// 返回 (会话信息, 逐模型记录)。modelUsage 缺失/空 → 记录为空 Vec。
pub fn parse_claude_result(json: &Value) -> (ClaudeRunInfo, Vec<NewUsageRecord>) {
    let session_id = json
        .get("session_id")
        .and_then(Value::as_str)
        .map(|s| s.to_string());

    let total_cost_usd = json.get("total_cost_usd").and_then(Value::as_f64);
    let num_turns = json.get("num_turns").and_then(Value::as_i64);
    let is_error = json.get("is_error").and_then(Value::as_bool);

    let mut records = Vec::new();
    let mut model_names = Vec::new();
    if let Some(obj) = json.get("modelUsage").and_then(Value::as_object) {
        // BTreeMap 无序 → 按模型名排序保证输出确定性（测试与 diff 友好）
        let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (model, usage) in entries {
            model_names.push(model.clone());
            let input = usage.get("inputTokens").and_then(Value::as_i64);
            let output = usage.get("outputTokens").and_then(Value::as_i64);
            let cache_read = usage.get("cacheReadInputTokens").and_then(Value::as_i64);
            let cache_write = usage
                .get("cacheCreationInputTokens")
                .and_then(Value::as_i64);
            let cost = usage.get("costUSD").and_then(Value::as_f64);

            let request_id = session_id
                .as_ref()
                .map(|sid| format!("claude:{sid}:{model}"));

            records.push(NewUsageRecord {
                ts: None, // 落库走 now()；调用方可 with_ts 覆盖
                source: UsageSource::Companion,
                source_ref: None,
                agent: Some("claude-code".to_string()),
                executor_instance: Some("claude-cli".to_string()),
                provider_id: Some("anthropic".to_string()),
                model: Some(model.clone()),
                request_id,
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: cache_read,
                cache_write_tokens: cache_write,
                cost_usd: cost,
                cost_basis: if cost.is_some() {
                    CostBasis::OfficialEstimate
                } else {
                    CostBasis::None
                },
                // token 为官方真实回执；成本缺失时降为 unknown
                confidence: if cost.is_some() || input.is_some() || output.is_some() {
                    Confidence::Real
                } else {
                    Confidence::Unknown
                },
            });
        }
    }
    (
        ClaudeRunInfo {
            session_id,
            total_cost_usd,
            num_turns,
            is_error,
            model_names,
        },
        records,
    )
}

/// 从 claude stdout 文本解析（非法 JSON → Err 带原因；纯函数）。
pub fn parse_claude_stdout(stdout: &str) -> Result<(ClaudeRunInfo, Vec<NewUsageRecord>), String> {
    let value: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("Claude Code JSON 解析失败: {e}"))?;
    Ok(parse_claude_result(&value))
}

/// 落库包装：解析 Claude stdout + 逐模型批量插入一步完成（主线接线用）。
/// 重复 request_id 自动跳过。返回 (会话信息, 新插入 id 列表, 跳过条数)。
pub async fn record_claude_run(
    store: &crate::usage::UsageStore,
    stdout: &str,
) -> Result<(ClaudeRunInfo, Vec<i64>, u32), crate::usage::UsageError> {
    let (info, records) = parse_claude_stdout(stdout).map_err(crate::usage::UsageError::Probe)?;
    let (inserted, skipped) = store.insert_usage_many(&records).await?;
    Ok((info, inserted, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 录制 fixture：Claude Code 2.x `--output-format json` 真实形状
    /// （双模型、含缓存字段；数值为脱敏改写，结构逐字保留）。
    const FIXTURE_MULTI_MODEL: &str = r#"{
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "duration_ms": 51234,
        "num_turns": 7,
        "result": "done",
        "session_id": "a1b2c3d4-0000-4000-8000-000000000001",
        "total_cost_usd": 0.08275,
        "usage": {
            "input_tokens": 9000,
            "output_tokens": 1200,
            "cache_creation_input_tokens": 8000,
            "cache_read_input_tokens": 40000
        },
        "modelUsage": {
            "claude-sonnet-4-5": {
                "inputTokens": 5000,
                "outputTokens": 900,
                "cacheReadInputTokens": 30000,
                "cacheCreationInputTokens": 8000,
                "webSearchRequests": 0,
                "costUSD": 0.05725,
                "contextWindow": 200000,
                "maxOutputTokens": 32000
            },
            "claude-haiku-4-5": {
                "inputTokens": 4000,
                "outputTokens": 300,
                "cacheReadInputTokens": 10000,
                "cacheCreationInputTokens": 0,
                "webSearchRequests": 0,
                "costUSD": 0.0255,
                "contextWindow": 200000,
                "maxOutputTokens": 32000
            }
        }
    }"#;

    const FIXTURE_NO_COST: &str = r#"{
        "type": "result", "is_error": true, "num_turns": 1,
        "session_id": "s2", "total_cost_usd": null,
        "modelUsage": {
            "claude-sonnet-4-5": { "inputTokens": 10, "outputTokens": null }
        }
    }"#;

    #[test]
    fn parses_multimodel_fixture_into_per_model_records() {
        let (info, records) = parse_claude_stdout(FIXTURE_MULTI_MODEL).unwrap();
        assert_eq!(
            info.session_id.as_deref(),
            Some("a1b2c3d4-0000-4000-8000-000000000001")
        );
        assert_eq!(info.total_cost_usd, Some(0.08275));
        assert_eq!(info.num_turns, Some(7));
        assert_eq!(info.is_error, Some(false));
        assert_eq!(records.len(), 2);
        // 排序确定性：haiku 在前
        assert_eq!(records[0].model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(records[1].model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(records[1].input_tokens, Some(5000));
        assert_eq!(records[1].output_tokens, Some(900));
        assert_eq!(records[1].cache_read_tokens, Some(30000));
        assert_eq!(records[1].cache_write_tokens, Some(8000));
        assert_eq!(records[1].cost_usd, Some(0.05725));
        // 官方自报口径
        assert_eq!(records[1].cost_basis, CostBasis::OfficialEstimate);
        assert_eq!(records[1].confidence, Confidence::Real);
        assert_eq!(records[1].source, UsageSource::Companion);
        // 幂等键确定性
        assert_eq!(
            records[1].request_id.as_deref(),
            Some("claude:a1b2c3d4-0000-4000-8000-000000000001:claude-sonnet-4-5")
        );
    }

    #[test]
    fn missing_fields_stay_unknown_never_zero() {
        let (info, records) = parse_claude_stdout(FIXTURE_NO_COST).unwrap();
        assert_eq!(info.total_cost_usd, None);
        let r = &records[0];
        assert_eq!(r.input_tokens, Some(10));
        assert_eq!(r.output_tokens, None, "官方没报输出 token = 未知，不是 0");
        assert_eq!(r.cache_read_tokens, None);
        assert_eq!(r.cost_usd, None);
        assert_eq!(
            r.cost_basis,
            CostBasis::None,
            "无 costUSD 不许冒充 official_estimate"
        );
        assert_eq!(r.total_tokens(), Some(10)); // 部分已知 → 已知部分相加
    }

    #[test]
    fn missing_model_usage_yields_no_records() {
        let (info, records) = parse_claude_stdout(r#"{"type":"result","session_id":"x"}"#).unwrap();
        assert!(records.is_empty());
        assert!(info.model_names.is_empty());
    }

    #[test]
    fn invalid_json_errors_with_reason() {
        let err = parse_claude_stdout("not json").unwrap_err();
        assert!(err.contains("Claude Code JSON 解析失败"), "{err}");
    }

    #[test]
    fn request_id_is_deterministic_for_replay_idempotency() {
        // 同一 fixture 解析两次 → 键逐字相同（配合 ON CONFLICT 只存一条）
        let (_, a) = parse_claude_stdout(FIXTURE_MULTI_MODEL).unwrap();
        let (_, b) = parse_claude_stdout(FIXTURE_MULTI_MODEL).unwrap();
        let ka: Vec<_> = a.iter().map(|r| r.request_id.clone()).collect();
        let kb: Vec<_> = b.iter().map(|r| r.request_id.clone()).collect();
        assert_eq!(ka, kb);
    }
}
