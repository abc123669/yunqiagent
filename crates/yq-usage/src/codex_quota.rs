// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! codex_quota.rs —— Codex 配额探测：`codex app-server --listen stdio://` JSON-RPC。
//!
//! 协议对齐 codex-rs app-server-protocol v2（`account/rateLimits/read`）：
//!   · 请求：`{"jsonrpc":"2.0","id":1,"method":"account/rateLimits/read","params":{}}`
//!   · 响应 result 为 GetAccountRateLimitsResponse（camelCase）：
//!     rateLimits.primary / rateLimits.secondary
//!       { usedPercent: i32, windowDurationMins: i64|null, resetsAt: unix秒|null }
//!     rateLimits.credits { hasCredits, unlimited, balance: string|null }
//!   · 进程即起即退：写完请求 → 读到匹配 id 的响应 → kill 子进程。
//!   · 超时保护：默认 20 秒（[`DEFAULT_PROBE_TIMEOUT`]），任何环节超时都
//!     返回带原因的 Err，**绝不返回半成品快照**。
//!
//! 落 quota_snapshots 由调用方做（[`quota_to_snapshots`] 把结构体拆成行）。
//! 解析全部走纯函数 + 录制 JSON 样本测试，不需要真 codex 二进制。

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::usage::NewQuotaSnapshot;
use crate::{QuotaKind, QuotaSource};

/// 探测超时默认值（任务书：20s）。
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// codex 子进程可执行名（PATH 解析）。
pub const CODEX_BIN: &str = "codex";

#[derive(Debug, Error)]
pub enum QuotaProbeError {
    #[error("启动 codex app-server 失败: {0}")]
    Spawn(String),
    #[error("codex app-server 无响应（探测超时 {0:?}）")]
    Timeout(Duration),
    #[error("JSON-RPC 通道错误: {0}")]
    Io(String),
    #[error("codex 返回 JSON-RPC 错误: {0}")]
    Remote(String),
    #[error("响应解析失败: {0}")]
    Parse(String),
}

/// RateLimitWindow（primary/secondary 共用）。
#[derive(Debug, Clone, PartialEq)]
pub struct RateWindow {
    /// 已用百分比（官方整数；None 保留 = 未知，绝不折算 0）。
    pub used_percent: Option<f64>,
    /// 窗口长度（分钟）。
    pub window_duration_mins: Option<i64>,
    /// 重置时刻（unix 秒 → DateTime）。
    pub resets_at: Option<DateTime<Utc>>,
}

/// credits 快照。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CreditsInfo {
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    /// 官方原文余额串（照存，不加工）。
    pub balance: Option<String>,
}

/// GetAccountRateLimitsResponse 的结构化投影（本模块公共出口）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CodexQuota {
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
    pub credits: Option<CreditsInfo>,
    /// 官方原文（整个 result 照存；落库时进 remaining）。
    pub raw: Option<Value>,
}

// ─────────────────────────── 纯函数：请求/解析 ───────────────────────────

/// 构造 JSON-RPC 请求行（不含换行）。纯函数，可断言。
pub fn build_read_request(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "account/rateLimits/read",
        "params": {}
    })
}

fn build_initialize_request(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "yunqiagent_usage",
                "title": "YunqiAgent Usage",
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
}

fn build_initialized_notification() -> Value {
    json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

fn parse_window(value: Option<&Value>) -> Option<RateWindow> {
    let obj = value.filter(|v| v.is_object())?;
    Some(RateWindow {
        used_percent: as_f64(obj.get("usedPercent")),
        window_duration_mins: obj.get("windowDurationMins").and_then(Value::as_i64),
        resets_at: obj
            .get("resetsAt")
            .and_then(Value::as_i64)
            .and_then(|secs| Utc.timestamp_opt(secs, 0).single()),
    })
}

fn parse_credits(value: Option<&Value>) -> Option<CreditsInfo> {
    let obj = value.filter(|v| v.is_object())?;
    Some(CreditsInfo {
        has_credits: obj.get("hasCredits").and_then(Value::as_bool),
        unlimited: obj.get("unlimited").and_then(Value::as_bool),
        balance: obj
            .get("balance")
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
    })
}

/// 解析指定请求 id 的 JSON-RPC 响应；通知和其他请求的响应会被跳过。
fn parse_rpc_result_line(line: &str, expected_id: i64) -> Result<Option<Value>, QuotaProbeError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| QuotaProbeError::Parse(format!("非法 JSON: {e}")))?;
    if value.get("id").and_then(Value::as_i64) != Some(expected_id) {
        return Ok(None);
    }
    if let Some(err) = value.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let code = err.get("code").and_then(Value::as_i64).unwrap_or_default();
        return Err(QuotaProbeError::Remote(format!(
            "code={code} message={msg}"
        )));
    }
    let result = value
        .get("result")
        .ok_or_else(|| QuotaProbeError::Parse("响应缺少 result 字段".into()))?;
    Ok(Some(result.clone()))
}

/// 解析 JSON-RPC quota 响应行（request id 固定为 1）。纯函数。
pub fn parse_rpc_line(line: &str) -> Result<Option<CodexQuota>, QuotaProbeError> {
    Ok(parse_rpc_result_line(line, 1)?.map(|result| parse_rate_limits_result(&result)))
}

/// 解析 GetAccountRateLimitsResponse 的 result 对象。纯函数、宽容：
/// 缺字段 = None（未知），绝不假装 0。
pub fn parse_rate_limits_result(result: &Value) -> CodexQuota {
    let snap = result.get("rateLimits");
    CodexQuota {
        primary: snap.and_then(|s| parse_window(s.get("primary"))),
        secondary: snap.and_then(|s| parse_window(s.get("secondary"))),
        credits: snap.and_then(|s| parse_credits(s.get("credits"))),
        raw: Some(result.clone()),
    }
}

/// 把探测结果拆成 quota_snapshots 行（rate_window × 2 + credits × 1，
/// None 分支不落行；remaining 一律官方原文 JSON）。
pub fn quota_to_snapshots(q: &CodexQuota) -> Vec<NewQuotaSnapshot> {
    let mut out = Vec::new();
    let raw_text = q
        .raw
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_default());
    for (slot, w) in [("primary", &q.primary), ("secondary", &q.secondary)] {
        if let Some(w) = w {
            out.push(NewQuotaSnapshot {
                ts: None,
                provider_id: Some(format!("codex:{slot}")),
                kind: QuotaKind::RateWindow,
                // 官方 usedPercent 可能越界（超额/异常值）；DB 有
                // CHECK (used_percent BETWEEN 0 AND 100)，不钳制会让整批快照写入失败。
                // 非有限值按未知处理（NULL），原始值仍完整保留在 remaining 里。
                used_percent: w
                    .used_percent
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 100.0) as f32),
                resets_at: w.resets_at,
                remaining: serde_json::to_string(&json!({
                    "slot": slot,
                    "usedPercent": w.used_percent,
                    "windowDurationMins": w.window_duration_mins,
                    "resetsAt": w.resets_at.map(|t| t.timestamp()),
                }))
                .ok(),
                source: QuotaSource::CodexAppServer,
            });
        }
    }
    if let Some(c) = &q.credits {
        out.push(NewQuotaSnapshot {
            ts: None,
            provider_id: Some("codex".into()),
            kind: QuotaKind::Credits,
            used_percent: None,
            resets_at: None,
            remaining: serde_json::to_string(&json!({
                "hasCredits": c.has_credits,
                "unlimited": c.unlimited,
                "balance": c.balance,
            }))
            .ok()
            .or_else(|| raw_text.clone()),
            source: QuotaSource::CodexAppServer,
        });
    }
    out
}

// ─────────────────────────── 子进程路径（非纯函数） ───────────────────────────

/// 从环境变量解析生效的 codex 路径与超时（优先 `YQ_CODEX_BIN` / `YQ_CODEX_PROBE_TIMEOUT_SECS`）。
pub fn resolve_probe_settings_with<F>(mut get: F) -> (String, Duration)
where
    F: FnMut(&str) -> Option<String>,
{
    let bin = get("YQ_CODEX_BIN")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CODEX_BIN.to_string());
    let timeout = get("YQ_CODEX_PROBE_TIMEOUT_SECS")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_PROBE_TIMEOUT);
    (bin, timeout)
}

/// 探测 codex 配额：起 `codex app-server --listen stdio://`，
/// 先完成 JSON-RPC initialize 握手，再读配额；进程即起即退并受超时保护。
///
/// 失败一律 Err 带原因（未安装 / 无响应 / 协议错误 / 解析失败）；
/// 落 quota_snapshots 由调用方做（见 [`UsageStore::probe_and_persist_codex_quota`]）。
pub async fn codex_quota_probe() -> Result<CodexQuota, QuotaProbeError> {
    let (bin, timeout) = resolve_probe_settings_with(|k| std::env::var(k).ok());
    codex_quota_probe_with(&bin, timeout).await
}

/// 参数化版本（测试/非常规安装路径用）。
pub async fn codex_quota_probe_with(
    bin: &str,
    timeout: Duration,
) -> Result<CodexQuota, QuotaProbeError> {
    let work = async {
        let mut child = Command::new(bin)
            .args(["app-server", "--listen", "stdio://"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| QuotaProbeError::Spawn(format!("{bin}: {e}")))?;
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| QuotaProbeError::Spawn("stdin 管道缺失".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| QuotaProbeError::Spawn("stdout 管道缺失".into()))?;
        let mut reader = BufReader::new(stdout).lines();
        write_rpc_message(stdin, &build_initialize_request(0)).await?;
        let _initialize_result = read_rpc_result(&mut reader, 0).await?;
        write_rpc_message(stdin, &build_initialized_notification()).await?;
        write_rpc_message(stdin, &build_read_request(1)).await?;
        let result = read_rpc_result(&mut reader, 1).await?;
        let quota = parse_rate_limits_result(&result);
        let _ = child.kill().await;
        Ok(quota)
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(inner) => inner,
        Err(_) => Err(QuotaProbeError::Timeout(timeout)),
    }
}

async fn write_rpc_message(
    stdin: &mut tokio::process::ChildStdin,
    message: &Value,
) -> Result<(), QuotaProbeError> {
    let line = format!("{message}\n");
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| QuotaProbeError::Io(format!("写请求失败: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| QuotaProbeError::Io(format!("flush 失败: {e}")))
}

async fn read_rpc_result(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected_id: i64,
) -> Result<Value, QuotaProbeError> {
    loop {
        let next = reader
            .next_line()
            .await
            .map_err(|e| QuotaProbeError::Io(format!("读响应失败: {e}")))?;
        let Some(line) = next else {
            return Err(QuotaProbeError::Io(
                "codex app-server stdout 提前关闭".into(),
            ));
        };
        if let Some(result) = parse_rpc_result_line(&line, expected_id)? {
            return Ok(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 录制样本（codex app-server v2 真实形状，2026-11）：
    /// primary 5 小时窗 + secondary 周窗 + credits 余额原文。
    const SAMPLE_FULL: &str = r#"{
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "limitId": "codex",
                "limitName": "Codex",
                "primary": { "usedPercent": 42, "windowDurationMins": 300, "resetsAt": 1762759200 },
                "secondary": { "usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1763256000 },
                "credits": { "hasCredits": true, "unlimited": false, "balance": "12.34" },
                "planType": "plus"
            },
            "rateLimitsByLimitId": null,
            "accountId": "acct-1"
        }
    }"#;

    #[test]
    fn quota_snapshots_clamp_out_of_range_percentages() {
        let raw = json!({
            "rateLimits": {
                "primary": { "usedPercent": 105 },
                "secondary": { "usedPercent": -3 }
            }
        });
        let rows = quota_to_snapshots(&parse_rate_limits_result(&raw));
        let primary = rows
            .iter()
            .find(|r| r.provider_id.as_deref() == Some("codex:primary"))
            .unwrap();
        let secondary = rows
            .iter()
            .find(|r| r.provider_id.as_deref() == Some("codex:secondary"))
            .unwrap();
        assert_eq!(primary.used_percent, Some(100.0));
        assert_eq!(secondary.used_percent, Some(0.0));
        assert!(
            primary.remaining.as_deref().unwrap().contains("105"),
            "原始值必须保留在 remaining 里"
        );
    }

    #[test]
    fn quota_snapshots_drop_non_finite_percentages() {
        let quota = CodexQuota {
            primary: Some(RateWindow {
                used_percent: Some(f64::NAN),
                window_duration_mins: None,
                resets_at: None,
            }),
            secondary: None,
            credits: None,
            raw: None,
        };
        let rows = quota_to_snapshots(&quota);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].used_percent, None, "NaN 必须落成 NULL");
    }

    #[test]
    fn request_shape_is_jsonrpc_v2() {
        let req = build_read_request(7);
        assert_eq!(req["jsonrpc"], json!("2.0"));
        assert_eq!(req["id"], json!(7));
        assert_eq!(req["method"], json!("account/rateLimits/read"));
        assert!(req["params"].is_object());
    }

    #[test]
    fn initialize_handshake_shapes_match_app_server_protocol() {
        let request = build_initialize_request(0);
        assert_eq!(request["id"], json!(0));
        assert_eq!(request["method"], json!("initialize"));
        assert_eq!(
            request["params"]["clientInfo"]["name"],
            json!("yunqiagent_usage")
        );

        let initialized = build_initialized_notification();
        assert_eq!(initialized["method"], json!("initialized"));
        assert!(
            initialized.get("id").is_none(),
            "initialized 是通知，不带 id"
        );
    }

    #[test]
    fn parses_full_recorded_response() {
        let quota = parse_rpc_line(SAMPLE_FULL)
            .unwrap()
            .expect("带 id 的响应必须出结果");
        let primary = quota.primary.as_ref().unwrap();
        assert_eq!(primary.used_percent, Some(42.0));
        assert_eq!(primary.window_duration_mins, Some(300));
        assert_eq!(
            primary.resets_at,
            Some(Utc.timestamp_opt(1762759200, 0).single().unwrap())
        );
        let secondary = quota.secondary.as_ref().unwrap();
        assert_eq!(secondary.used_percent, Some(7.0));
        assert_eq!(secondary.window_duration_mins, Some(10080));
        let credits = quota.credits.as_ref().unwrap();
        assert_eq!(credits.has_credits, Some(true));
        assert_eq!(credits.unlimited, Some(false));
        assert_eq!(credits.balance.as_deref(), Some("12.34"));
        assert!(quota.raw.is_some(), "官方原文必须照存");
    }

    #[test]
    fn parses_sparse_response_without_inventing_zeros() {
        // 录制样本：api-key 账号，无窗口无 credits
        let line = r#"{"jsonrpc":"2.0","id":1,"result":{"rateLimits":{"primary":null,"secondary":null,"credits":null}}}"#;
        let quota = parse_rpc_line(line).unwrap().unwrap();
        assert!(quota.primary.is_none());
        assert!(quota.secondary.is_none());
        assert!(quota.credits.is_none());
        assert!(
            quota_to_snapshots(&quota).is_empty(),
            "全未知不落任何快照行"
        );
    }

    #[test]
    fn null_fields_stay_unknown() {
        let line = r#"{"jsonrpc":"2.0","id":1,"result":{"rateLimits":{"primary":{"usedPercent":0,"windowDurationMins":null,"resetsAt":null}}}}"#;
        let quota = parse_rpc_line(line).unwrap().unwrap();
        let p = quota.primary.as_ref().unwrap();
        assert_eq!(p.used_percent, Some(0.0)); // 0% 是官方真值，与"未知"区分
        assert_eq!(p.window_duration_mins, None);
        assert_eq!(p.resets_at, None);
    }

    #[test]
    fn remote_error_maps_to_err_with_reason() {
        let line =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#;
        let err = parse_rpc_line(line).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("-32601"), "{text}");
        assert!(text.contains("method not found"), "{text}");
    }

    #[test]
    fn skips_notifications_and_garbage_lines() {
        assert!(parse_rpc_line("").unwrap().is_none());
        assert!(
            parse_rpc_line("{\"jsonrpc\":\"2.0\",\"method\":\"account/updated\"}")
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            parse_rpc_line("not json at all"),
            Err(QuotaProbeError::Parse(_))
        ));
    }

    #[test]
    fn snapshots_split_per_slot_with_raw_text() {
        let quota = parse_rpc_line(SAMPLE_FULL).unwrap().unwrap();
        let snaps = quota_to_snapshots(&quota);
        assert_eq!(snaps.len(), 3, "primary + secondary + credits");
        assert_eq!(snaps[0].provider_id.as_deref(), Some("codex:primary"));
        assert_eq!(snaps[0].kind, QuotaKind::RateWindow);
        assert_eq!(snaps[0].used_percent, Some(42.0));
        assert_eq!(snaps[2].kind, QuotaKind::Credits);
        assert!(snaps[2].remaining.as_deref().unwrap().contains("12.34"));
        // remaining 必须是合法 JSON 原文
        for s in &snaps {
            serde_json::from_str::<Value>(s.remaining.as_deref().unwrap()).unwrap();
        }
    }

    // 真 codex 子进程路径：本机/CI 无 codex 时跳过（Err(Spawn) 即证明错误分支可用）。
    #[tokio::test]
    async fn probe_fails_gracefully_when_binary_missing() {
        let err = codex_quota_probe_with("definitely-not-codex-bin", Duration::from_millis(500))
            .await
            .expect_err("不存在的二进制必须 Err");
        assert!(matches!(err, QuotaProbeError::Spawn(_)), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_initializes_before_reading_quota() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("yq-codex-quota-{unique}.sh"));
        let script = r##"#!/bin/sh
IFS= read -r init || exit 10
case "$init" in *'"method":"initialize"'*) ;; *) exit 11;; esac
printf '%s\n' '{"id":0,"result":{"userAgent":"test"}}'
IFS= read -r initialized || exit 12
case "$initialized" in *'"method":"initialized"'*) ;; *) exit 13;; esac
IFS= read -r quota || exit 14
case "$quota" in *'"method":"account/rateLimits/read"'*) ;; *) exit 15;; esac
printf '%s\n' '{"id":1,"result":{"rateLimits":{"primary":{"usedPercent":23}}}}'
"##;
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, script.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).unwrap();

        // Linux can return ETXTBSY if the new script is executed before the
        // write is fully closed. Retry only that race; a protocol failure still fails.
        let bin = path.to_str().unwrap();
        let mut result = codex_quota_probe_with(bin, Duration::from_secs(2)).await;
        for _ in 0..5 {
            let busy = matches!(&result, Err(QuotaProbeError::Spawn(message)) if message.contains("Text file busy"));
            if !busy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            result = codex_quota_probe_with(bin, Duration::from_secs(2)).await;
        }
        let _ = std::fs::remove_file(&path);
        let quota = result.expect("协议握手后应能读取配额");
        assert_eq!(quota.primary.unwrap().used_percent, Some(23.0));
    }

    #[test]
    fn b20_codex_probe_settings_defaults_and_env_override() {
        let (bin, timeout) = resolve_probe_settings_with(|_| None);
        assert_eq!(bin, CODEX_BIN);
        assert_eq!(timeout, DEFAULT_PROBE_TIMEOUT);

        let (bin2, timeout2) = resolve_probe_settings_with(|k| match k {
            "YQ_CODEX_BIN" => Some("/opt/custom/bin/codex".into()),
            "YQ_CODEX_PROBE_TIMEOUT_SECS" => Some("45".into()),
            _ => None,
        });
        assert_eq!(bin2, "/opt/custom/bin/codex");
        assert_eq!(timeout2, Duration::from_secs(45));
    }
}
