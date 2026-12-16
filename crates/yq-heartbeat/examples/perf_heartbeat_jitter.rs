// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B15 心跳调度精度实测基准（对照 SPEC §17 `心跳调度精度 ±1s`）。
//!
//! 用法：
//!   `cargo run --release --locked -p yq-heartbeat --example perf_heartbeat_jitter -- --ticks 10 --interval-ms 1000`
//!
//! 安全纪律：
//! - 仅在 `std::env::temp_dir()` 下创建一次性临时目录与空清单文件，跑完自动清理；
//! - 绝不触碰宿主机用户主配置目录。

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use yq_heartbeat::{HeartbeatConfig, Target};

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p)
        .round()
        .clamp(0.0, (sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut ticks: usize = 10;
    let mut interval_ms: u64 = 1000;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--ticks" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    ticks = v.parse().unwrap_or(10).clamp(2, 60);
                }
            }
            "--interval-ms" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    interval_ms = v.parse().unwrap_or(1000).clamp(50, 5000);
                }
            }
            _ => {}
        }
        i += 1;
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_root = std::env::temp_dir().join(format!(
        "yq-heartbeat-jitter-{}-{nonce}",
        std::process::id()
    ));
    let local_dir = tmp_root.join("heartbeat");
    std::fs::create_dir_all(&local_dir)?;
    let checklist_path = tmp_root.join("HEARTBEAT.md");
    std::fs::write(&checklist_path, "# 基准测试空清单\n")?;

    let cfg = HeartbeatConfig {
        every: Some(Duration::from_millis(interval_ms)),
        active_hours: ("00:00".to_string(), "23:59".to_string()),
        target: Target::Local,
        local_dir,
        include_reasoning: false,
        checklist_path,
        ..HeartbeatConfig::default()
    };

    let expected_ms = interval_ms as f64;
    let mut handle = yq_heartbeat::spawn(cfg);
    let mut last_tick = Instant::now();
    let mut actual_intervals_ms = Vec::with_capacity(ticks);
    let mut signed_jitters_ms = Vec::with_capacity(ticks);
    let mut abs_jitters_ms = Vec::with_capacity(ticks);

    // 使用非阻塞 try_recv + 1ms 轮询，贴合主事件循环消费模式且避免引入大采样误差。
    let poll_step = Duration::from_millis(1);
    let max_wait = Duration::from_millis(interval_ms.saturating_mul((ticks as u64) + 5) + 5000);
    let overall_start = Instant::now();

    while actual_intervals_ms.len() < ticks {
        if let Some(_tick) = handle.try_recv() {
            let now = Instant::now();
            let elapsed_ms = now.duration_since(last_tick).as_secs_f64() * 1000.0;
            last_tick = now;
            let signed_jitter = elapsed_ms - expected_ms;
            actual_intervals_ms.push(round3(elapsed_ms));
            signed_jitters_ms.push(round3(signed_jitter));
            abs_jitters_ms.push(round3(signed_jitter.abs()));
        } else {
            if overall_start.elapsed() > max_wait {
                let _ = std::fs::remove_dir_all(&tmp_root);
                return Err("等待心跳触发超时".into());
            }
            tokio::time::sleep(poll_step).await;
        }
    }

    drop(handle);
    let _ = std::fs::remove_dir_all(&tmp_root);

    let mut sorted_abs = abs_jitters_ms.clone();
    sorted_abs.sort_by(|a, b| a.total_cmp(b));
    let mean_abs = sorted_abs.iter().sum::<f64>() / (sorted_abs.len() as f64);
    let max_abs = *sorted_abs.last().unwrap_or(&0.0);
    let within_1s_budget = max_abs < 1000.0;

    let fmt_vec = |vals: &[f64]| -> String {
        vals.iter()
            .map(|v| format!("{v:.3}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    println!(
        "{{\n  \"ticks\": {ticks},\n  \"expected_interval_ms\": {interval_ms},\n  \"poll_step_ms\": 1,\n  \"actual_intervals_ms\": [{}],\n  \"signed_jitters_ms\": [{}],\n  \"jitter_ms\": {{\n    \"min_abs_ms\": {:.3},\n    \"p50_abs_ms\": {:.3},\n    \"p90_abs_ms\": {:.3},\n    \"p95_abs_ms\": {:.3},\n    \"p99_abs_ms\": {:.3},\n    \"max_abs_ms\": {:.3},\n    \"mean_abs_ms\": {:.3}\n  }},\n  \"within_1s_budget\": {}\n}}",
        fmt_vec(&actual_intervals_ms),
        fmt_vec(&signed_jitters_ms),
        round3(*sorted_abs.first().unwrap_or(&0.0)),
        round3(percentile(&sorted_abs, 0.50)),
        round3(percentile(&sorted_abs, 0.90)),
        round3(percentile(&sorted_abs, 0.95)),
        round3(percentile(&sorted_abs, 0.99)),
        round3(max_abs),
        round3(mean_abs),
        within_1s_budget
    );

    Ok(())
}
