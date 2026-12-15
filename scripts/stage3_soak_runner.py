#!/usr/bin/env python3
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
"""B14 可复现 `stage3_soak` 真实长跑浸泡与系统指标采样器。

功能：
1. 在隔离回环 PostgreSQL（`127.0.0.1` + 用户 `yq_test`）上新建一次性数据库，运行编译好的
   `stage3_soak` 真二进制（`YQ_SOAK_SECONDS` 目标 7200s=2h，最短 1800s=30m）。
2. 可选同时拉起真实 Release `yunqiagent gateway` 伴随常驻进程（独立临时 `HOME`、独立临时库、
   回环监听 + 随机 Bearer Token），在每个采样周期对其执行 `/health` 与 `/api/v1/status` 真库探活。
3. 按 `--interval-seconds` 持续采样：
   - `stage3_soak` 进程：VmRSS / VmHWM / VmSize / Threads / 打开 FD 数
   - 伴随 `yunqiagent gateway` 进程：VmRSS / Threads / 打开 FD 数 / HTTP 探活延迟与错误数
   - 隔离 PG：按库活跃连接数、实例总连接数、可选容器内存（`docker stats`）
   - `cognitive_events`：累计 `quiet` 观察、区间吞吐（obs/s）、瞬时在途非 quiet 行、总 `model_calls`
4. 跑完后核验终态错误率、计算漂移与诚实边界（`< 7200s` 不得标记 2h/6h/24h 已验收），输出 JSON 与 Markdown 表。

安全红线：
- 强制仅允许 `127.0.0.1` + `yq_test` 测试库，绝不触碰生产库或 `~/.yunqiagent/`。
- 输出 JSON / Markdown / 标准输出绝不包含数据库口令或网关 Token。
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any
import urllib.error
from urllib.parse import unquote, urlparse
import urllib.request
from uuid import uuid4

SHANGHAI_TZ = timezone(timedelta(hours=8))
NO_PROXY_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def shanghai_now_iso() -> str:
    return datetime.now(SHANGHAI_TZ).isoformat(timespec="seconds")


def parse_proc_status(text: str) -> dict[str, int]:
    """解析 `/proc/<pid>/status` 中的 VmRSS/VmHWM/VmSize (kB) 与 Threads。"""
    out: dict[str, int] = {}
    mapping = {
        "VmRSS:": "vm_rss_kb",
        "VmHWM:": "vm_hwm_kb",
        "VmSize:": "vm_size_kb",
        "Threads:": "threads",
    }
    for line in text.splitlines():
        for prefix, key in mapping.items():
            if line.startswith(prefix):
                parts = line[len(prefix) :].split()
                if parts:
                    try:
                        out[key] = int(parts[0])
                    except ValueError:
                        pass
                break
    return out


def sample_process(pid: int) -> dict[str, int] | None:
    """读取指定 PID 的内存、线程与打开文件描述符数量。"""
    try:
        status_text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
        metrics = parse_proc_status(status_text)
        fd_count = len(os.listdir(f"/proc/{pid}/fd"))
        metrics["fd_count"] = fd_count
        return metrics if "vm_rss_kb" in metrics else None
    except OSError:
        return None


def parse_docker_mem_mib(raw: str) -> float | None:
    """解析 `docker stats --format '{{.MemUsage}}'` 第一段（如 '81.42MiB / 15.6GiB' -> 81.42）。"""
    head = raw.strip().split("/")[0].strip()
    m = re.match(r"^([0-9]+(?:\.[0-9]+)?)\s*([KMGT]?i?B)$", head, re.IGNORECASE)
    if not m:
        return None
    val = float(m.group(1))
    unit = m.group(2).lower()
    factors = {
        "b": 1.0 / (1024.0 * 1024.0),
        "kb": 1000.0 / (1024.0 * 1024.0),
        "kib": 1.0 / 1024.0,
        "mb": (1000.0 * 1000.0) / (1024.0 * 1024.0),
        "mib": 1.0,
        "gb": (1000.0**3) / (1024.0 * 1024.0),
        "gib": 1024.0,
        "tb": (1000.0**4) / (1024.0 * 1024.0),
        "tib": 1024.0 * 1024.0,
    }
    factor = factors.get(unit)
    return round(val * factor, 2) if factor is not None else None


def sample_container_mem_mib(container: str | None) -> float | None:
    if not container:
        return None
    try:
        out = subprocess.run(
            ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container],
            capture_output=True,
            text=True,
            timeout=10,
            check=True,
        ).stdout.strip()
        return parse_docker_mem_mib(out)
    except Exception:
        return None


def parse_stage3_output(text: str) -> dict[str, int] | None:
    m = re.search(
        r"stage3 soak:\s+elapsed_ms=(\d+)\s+observations=(\d+)\s+model_calls=(\d+)",
        text,
    )
    if not m:
        return None
    return {
        "elapsed_ms": int(m.group(1)),
        "observations": int(m.group(2)),
        "model_calls": int(m.group(3)),
    }


def summarize_int_series(values: list[int]) -> dict[str, Any]:
    if not values:
        return {"count": 0, "min": 0, "max": 0, "avg": 0.0, "first": 0, "last": 0, "delta": 0}
    return {
        "count": len(values),
        "min": min(values),
        "max": max(values),
        "avg": round(statistics.fmean(values), 2),
        "first": values[0],
        "last": values[-1],
        "delta": values[-1] - values[0],
    }


def summarize_soak_run(
    *,
    requested_seconds: int,
    actual_elapsed_seconds: float,
    exit_code: int,
    parsed_stdout: dict[str, int] | None,
    final_quiet_rows: int,
    final_non_quiet_rows: int,
    final_model_calls: int,
    samples: list[dict[str, Any]],
    gateway_enabled: bool,
) -> dict[str, Any]:
    total_final_rows = final_quiet_rows + final_non_quiet_rows
    error_rate = (
        round((final_non_quiet_rows / total_final_rows) * 100.0, 4)
        if total_final_rows > 0
        else (0.0 if exit_code == 0 else 100.0)
    )
    soak_rss = [s["soak_vm_rss_kb"] for s in samples if s.get("soak_vm_rss_kb") is not None]
    soak_fd = [s["soak_fd_count"] for s in samples if s.get("soak_fd_count") is not None]
    soak_threads = [s["soak_threads"] for s in samples if s.get("soak_threads") is not None]
    soak_pg = [s["soak_pg_conns"] for s in samples if s.get("soak_pg_conns") is not None]
    pg_mem = [s["pg_container_mem_mib"] for s in samples if s.get("pg_container_mem_mib") is not None]

    observations = parsed_stdout["observations"] if parsed_stdout else final_quiet_rows
    throughput = (
        round(observations / actual_elapsed_seconds, 4) if actual_elapsed_seconds > 0 else 0.0
    )

    gw_summary: dict[str, Any] | None = None
    gw_failed_probes = 0
    if gateway_enabled:
        gw_rss = [s["gw_vm_rss_kb"] for s in samples if s.get("gw_vm_rss_kb") is not None]
        gw_fd = [s["gw_fd_count"] for s in samples if s.get("gw_fd_count") is not None]
        gw_threads = [s["gw_threads"] for s in samples if s.get("gw_threads") is not None]
        gw_pg = [s["gw_pg_conns"] for s in samples if s.get("gw_pg_conns") is not None]
        gw_lat = [s["gw_status_ms"] for s in samples if s.get("gw_status_ms") is not None]
        gw_total_probes = sum(1 for s in samples if s.get("gw_probe_ok") is not None)
        gw_failed_probes = sum(1 for s in samples if s.get("gw_probe_ok") is False)
        gw_summary = {
            "vm_rss_kb": summarize_int_series(gw_rss),
            "fd_count": summarize_int_series(gw_fd),
            "threads": summarize_int_series(gw_threads),
            "pg_conns": summarize_int_series(gw_pg),
            "probes_total": gw_total_probes,
            "probes_failed": gw_failed_probes,
            "probe_error_rate_pct": (
                round((gw_failed_probes / gw_total_probes) * 100.0, 4)
                if gw_total_probes > 0
                else 0.0
            ),
            "status_latency_ms": {
                "min": round(min(gw_lat), 2) if gw_lat else 0.0,
                "avg": round(statistics.fmean(gw_lat), 2) if gw_lat else 0.0,
                "max": round(max(gw_lat), 2) if gw_lat else 0.0,
            },
        }

    meets_30m = actual_elapsed_seconds >= 1800.0
    meets_2h = actual_elapsed_seconds >= 7200.0
    passed = (
        exit_code == 0
        and final_non_quiet_rows == 0
        and final_model_calls == 0
        and total_final_rows > 0
        and gw_failed_probes == 0
    )

    if not passed:
        honest_tier = "failed"
    elif meets_2h:
        honest_tier = "passed_2h_formal_tier"
    elif meets_30m:
        honest_tier = "passed_30m_extended_below_2h_target"
    else:
        honest_tier = "passed_short_tier_below_30m"

    return {
        "passed": passed,
        "honest_tier": honest_tier,
        "meets_30m_minimum": meets_30m,
        "meets_2h_target": meets_2h,
        "requested_seconds": requested_seconds,
        "actual_elapsed_seconds": round(actual_elapsed_seconds, 3),
        "exit_code": exit_code,
        "observations": observations,
        "final_quiet_rows": final_quiet_rows,
        "final_non_quiet_rows": final_non_quiet_rows,
        "final_model_calls": final_model_calls,
        "error_rate_pct": error_rate,
        "throughput_obs_per_sec": throughput,
        "sample_count": len(samples),
        "soak_vm_rss_kb": summarize_int_series(soak_rss),
        "soak_fd_count": summarize_int_series(soak_fd),
        "soak_threads": summarize_int_series(soak_threads),
        "soak_pg_conns": summarize_int_series(soak_pg),
        "pg_container_mem_mib": {
            "min": min(pg_mem) if pg_mem else None,
            "max": max(pg_mem) if pg_mem else None,
            "first": pg_mem[0] if pg_mem else None,
            "last": pg_mem[-1] if pg_mem else None,
            "delta": round(pg_mem[-1] - pg_mem[0], 2) if len(pg_mem) >= 2 else 0.0,
        },
        "gateway": gw_summary,
    }


def render_markdown_table(samples: list[dict[str, Any]], gateway_enabled: bool) -> str:
    if gateway_enabled:
        lines = [
            "| 采样时刻（CST） | 耗时(s) | soak VmRSS (kB) | soak 线程 | soak FD | soak PG连接 | GW VmRSS (kB) | GW 线程 | GW FD | GW PG连接 | GW /status(ms) | PG容器内存(MiB) | 累计quiet | 区间增量 | 区间TPS(obs/s) | 瞬时非quiet | 模型调用 |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for s in samples:
            lines.append(
                f"| `{s['timestamp']}` | {s['elapsed_s']} | {s.get('soak_vm_rss_kb', '-')} | "
                f"{s.get('soak_threads', '-')} | {s.get('soak_fd_count', '-')} | {s.get('soak_pg_conns', '-')} | "
                f"{s.get('gw_vm_rss_kb', '-')} | {s.get('gw_threads', '-')} | {s.get('gw_fd_count', '-')} | "
                f"{s.get('gw_pg_conns', '-')} | {s.get('gw_status_ms', '-')} | "
                f"{s.get('pg_container_mem_mib', '-')} | {s['quiet_count']} | +{s['delta_quiet']} | "
                f"{s['interval_tps']:.4f} | {s['non_quiet_count']} | {s['model_calls']} |"
            )
    else:
        lines = [
            "| 采样时刻（CST） | 耗时(s) | VmRSS (kB) | VmSize (kB) | 线程 | FD | PG连接 | PG容器内存(MiB) | 累计quiet | 区间增量 | 区间TPS(obs/s) | 瞬时非quiet | 模型调用 |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for s in samples:
            lines.append(
                f"| `{s['timestamp']}` | {s['elapsed_s']} | {s.get('soak_vm_rss_kb', '-')} | "
                f"{s.get('soak_vm_size_kb', '-')} | {s.get('soak_threads', '-')} | "
                f"{s.get('soak_fd_count', '-')} | {s.get('soak_pg_conns', '-')} | "
                f"{s.get('pg_container_mem_mib', '-')} | {s['quiet_count']} | +{s['delta_quiet']} | "
                f"{s['interval_tps']:.4f} | {s['non_quiet_count']} | {s['model_calls']} |"
            )
    return "\n".join(lines) + "\n"


def probe_gateway(port: int, token: str) -> tuple[bool, float]:
    """探测本地回环 gateway `/health` 与带鉴权 `/api/v1/status`。"""
    t0 = time.perf_counter()
    try:
        with NO_PROXY_OPENER.open(f"http://127.0.0.1:{port}/health", timeout=5.0) as resp:
            if resp.status != 200:
                return False, round((time.perf_counter() - t0) * 1000.0, 2)
            resp.read()
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/api/v1/status",
            headers={"Authorization": f"Bearer {token}"},
        )
        t1 = time.perf_counter()
        with NO_PROXY_OPENER.open(req, timeout=5.0) as resp:
            body = resp.read()
            ok = resp.status == 200 and len(body) > 0
            return ok, round((time.perf_counter() - t1) * 1000.0, 2)
    except Exception:
        return False, round((time.perf_counter() - t0) * 1000.0, 2)


def run_self_test() -> int:
    sample_proc = (
        "Name:\tstage3_soak\n"
        "VmSize:\t  88468 kB\n"
        "VmHWM:\t  16800 kB\n"
        "VmRSS:\t  16480 kB\n"
        "Threads:\t2\n"
    )
    parsed_proc = parse_proc_status(sample_proc)
    assert parsed_proc == {
        "vm_size_kb": 88468,
        "vm_hwm_kb": 16800,
        "vm_rss_kb": 16480,
        "threads": 2,
    }, parsed_proc
    assert parse_docker_mem_mib("81.42MiB / 15.6GiB") == 81.42
    assert parse_docker_mem_mib("1.5GiB / 15.6GiB") == 1536.0
    parsed_out = parse_stage3_output("stage3 soak: elapsed_ms=1803210 observations=355 model_calls=0")
    assert parsed_out == {"elapsed_ms": 1803210, "observations": 355, "model_calls": 0}

    fake_samples = [
        {
            "timestamp": "15:00:00+08:00",
            "elapsed_s": 5,
            "soak_vm_rss_kb": 16480,
            "soak_vm_size_kb": 88468,
            "soak_threads": 2,
            "soak_fd_count": 14,
            "soak_pg_conns": 3,
            "gw_vm_rss_kb": 13100,
            "gw_threads": 16,
            "gw_fd_count": 18,
            "gw_pg_conns": 2,
            "gw_probe_ok": True,
            "gw_status_ms": 2.4,
            "pg_container_mem_mib": 78.2,
            "quiet_count": 2,
            "delta_quiet": 2,
            "interval_tps": 0.4,
            "non_quiet_count": 0,
            "model_calls": 0,
        },
        {
            "timestamp": "15:30:00+08:00",
            "elapsed_s": 1805,
            "soak_vm_rss_kb": 16520,
            "soak_vm_size_kb": 88468,
            "soak_threads": 2,
            "soak_fd_count": 14,
            "soak_pg_conns": 3,
            "gw_vm_rss_kb": 13220,
            "gw_threads": 16,
            "gw_fd_count": 18,
            "gw_pg_conns": 2,
            "gw_probe_ok": True,
            "gw_status_ms": 2.1,
            "pg_container_mem_mib": 82.5,
            "quiet_count": 356,
            "delta_quiet": 354,
            "interval_tps": 0.1967,
            "non_quiet_count": 0,
            "model_calls": 0,
        },
    ]
    summary_30m = summarize_soak_run(
        requested_seconds=1800,
        actual_elapsed_seconds=1803.21,
        exit_code=0,
        parsed_stdout=parsed_out,
        final_quiet_rows=356,
        final_non_quiet_rows=0,
        final_model_calls=0,
        samples=fake_samples,
        gateway_enabled=True,
    )
    assert summary_30m["passed"] is True
    assert summary_30m["meets_30m_minimum"] is True
    assert summary_30m["meets_2h_target"] is False
    assert summary_30m["honest_tier"] == "passed_30m_extended_below_2h_target"
    assert summary_30m["soak_vm_rss_kb"]["delta"] == 40
    assert summary_30m["gateway"]["probes_failed"] == 0

    summary_fail = summarize_soak_run(
        requested_seconds=1800,
        actual_elapsed_seconds=1803.21,
        exit_code=0,
        parsed_stdout=parsed_out,
        final_quiet_rows=355,
        final_non_quiet_rows=1,
        final_model_calls=0,
        samples=fake_samples,
        gateway_enabled=False,
    )
    assert summary_fail["passed"] is False
    assert summary_fail["honest_tier"] == "failed"

    md = render_markdown_table(fake_samples, gateway_enabled=True)
    assert "GW /status(ms)" in md and "15:30:00+08:00" in md

    print(
        json.dumps(
            {
                "self_test": "passed",
                "checked_at": shanghai_now_iso(),
                "checks": [
                    "parse_proc_status",
                    "parse_docker_mem_mib",
                    "parse_stage3_output",
                    "summarize_30m_honest_boundary",
                    "summarize_failure_detection",
                    "render_markdown_table",
                ],
            },
            ensure_ascii=False,
        )
    )
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="运行隔离 PG + 真二进制 stage3_soak 长跑并按间隔采集系统指标"
    )
    parser.add_argument("--self-test", action="store_true", help="离线自检（不启动数据库或二进制）")
    parser.add_argument("--soak-bin", type=Path, help="预编译的 stage3_soak 测试二进制路径")
    parser.add_argument("--psql", type=Path, help="psql 可执行文件或隔离容器包装脚本路径")
    parser.add_argument(
        "--database-url",
        default="",
        help="隔离 PostgreSQL 基地址（默认读取环境变量 YQ_TEST_DATABASE_URL，必须 127.0.0.1 + yq_test）",
    )
    parser.add_argument(
        "--duration-seconds",
        type=int,
        default=1800,
        help="目标浸泡秒数（YQ_SOAK_SECONDS，范围 10..=86400，默认 1800=30m；正式 2h=7200）",
    )
    parser.add_argument(
        "--interval-seconds",
        type=int,
        default=60,
        help="指标采样间隔秒数（默认 60s）",
    )
    parser.add_argument(
        "--gateway-bin",
        type=Path,
        default=None,
        help="可选：伴随常驻的真实 Release yunqiagent 二进制，将同步运行 gateway 探活与采样",
    )
    parser.add_argument(
        "--pg-container",
        default=None,
        help="可选：隔离 PG Docker 容器名，用于采集 docker stats 容器内存",
    )
    parser.add_argument("--report-out", type=Path, default=None, help="结构化 JSON 报告输出路径")
    parser.add_argument("--markdown-out", type=Path, default=None, help="Markdown 采样表输出路径")
    parser.add_argument("--keep-db", action="store_true", help="结束后保留临时数据库（默认自动销毁）")
    return parser


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()
    if args.self_test:
        return run_self_test()

    if not args.soak_bin or not args.psql:
        parser.error("实跑模式必须传入 --soak-bin 与 --psql")
    args.soak_bin = args.soak_bin.resolve()
    args.psql = args.psql.resolve()
    if args.gateway_bin is not None:
        args.gateway_bin = args.gateway_bin.resolve()
    if not (10 <= args.duration_seconds <= 86400):
        parser.error("--duration-seconds 必须在 10..=86400 范围内")
    if args.interval_seconds < 1:
        parser.error("--interval-seconds 必须 >= 1")

    base_url = args.database_url or os.environ.get("YQ_TEST_DATABASE_URL", "")
    if not base_url:
        raise SystemExit("缺少隔离库连接串：请传入 --database-url 或设置 YQ_TEST_DATABASE_URL")
    server = urlparse(base_url)
    if server.hostname != "127.0.0.1" or server.username != "yq_test" or server.port is None:
        raise SystemExit("安全红线：仅允许连接 127.0.0.1 回环地址且用户为 yq_test 的隔离测试库")

    run_id = uuid4().hex[:10]
    soak_db = f"yq_soak_b14_{run_id}"
    gw_db = f"yq_soak_gw_{run_id}"
    soak_url = server._replace(path=f"/{soak_db}").geturl()
    gw_url = server._replace(path=f"/{gw_db}").geturl()

    pg_env = os.environ.copy()
    pg_env["PGPASSWORD"] = unquote(server.password or "")

    def sql(statement: str, database: str = soak_db) -> str:
        return subprocess.run(
            [
                str(args.psql),
                "-XAtw",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                "127.0.0.1",
                "-p",
                str(server.port),
                "-U",
                "yq_test",
                "-d",
                database,
                "-c",
                statement,
            ],
            env=pg_env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=30,
            check=True,
        ).stdout.strip()

    def drop_db(dbname: str) -> None:
        try:
            sql(
                f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity "
                f"WHERE datname = '{dbname}' AND pid <> pg_backend_pid();",
                "postgres",
            )
            sql(f"DROP DATABASE IF EXISTS {dbname};", "postgres")
        except Exception:
            pass

    sql(f"CREATE DATABASE {soak_db};", "postgres")
    gw_proc: subprocess.Popen[str] | None = None
    gw_home: Path | None = None
    gw_port: int | None = None
    gw_token = ""
    soak_proc: subprocess.Popen[str] | None = None
    soak_log_path = Path(tempfile.mkdtemp(prefix="yq-stage3-soak-")) / "soak_stdout.log"

    try:
        if args.gateway_bin is not None:
            sql(f"CREATE DATABASE {gw_db};", "postgres")
            gw_home = Path(tempfile.mkdtemp(prefix="yq-soak-gw-home-"))
            cfg_dir = gw_home / ".yunqiagent"
            cfg_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
            cfg_file = cfg_dir / "config.toml"
            cfg_file.touch(mode=0o600)
            escaped_gw_url = gw_url.replace("\\", "\\\\").replace('"', '\\"')
            cfg_file.write_text(
                f'[database]\nurl = "{escaped_gw_url}"\n\n'
                '[llm]\n'
                'base_url = "http://127.0.0.1:9/v1"\n'
                'api_key = "soak-unused-placeholder"\n'
                'model = "soak-unused"\n'
                'temperature = 0.7\n'
                'max_tokens = 2048\n'
                'timeout_secs = 30\n\n'
                '[life]\nenabled = false\n\n'
                '[gateway]\nbind = "127.0.0.1:0"\nenable_outbox_push = false\n',
                encoding="utf-8",
            )
            gw_env = os.environ.copy()
            gw_env["HOME"] = str(gw_home)
            gw_env["USERPROFILE"] = str(gw_home)
            gw_env["DATABASE_URL"] = gw_url
            gw_env["RUST_LOG"] = "warn"
            gw_env["NO_PROXY"] = "127.0.0.1,localhost"
            for drop_k in (
                "YQ_LLM_API_KEY",
                "YQ_LLM_BASE_URL",
                "YQ_EMBEDDING_URL",
                "YQ_EMBEDDING_TOKEN",
                "YQ_TEST_DATABASE_URL",
                "PGPASSWORD",
            ):
                gw_env.pop(drop_k, None)

            subprocess.run(
                [str(args.gateway_bin), "migrate"],
                cwd=gw_home,
                env=gw_env,
                check=True,
                capture_output=True,
                text=True,
                timeout=60,
            )

            with socket.create_server(("127.0.0.1", 0)) as probe_sock:
                gw_port = probe_sock.getsockname()[1]
            gw_token = "yqgw_" + secrets.token_hex(24)
            gw_log = (gw_home / "gateway.log").open("w", encoding="utf-8")
            gw_proc = subprocess.Popen(
                [
                    str(args.gateway_bin),
                    "gateway",
                    "--bind",
                    f"127.0.0.1:{gw_port}",
                    "--token",
                    gw_token,
                ],
                cwd=gw_home,
                env=gw_env,
                stdout=gw_log,
                stderr=gw_log,
                text=True,
            )
            deadline = time.monotonic() + 20.0
            ready = False
            while time.monotonic() < deadline:
                if gw_proc.poll() is not None:
                    raise RuntimeError(f"伴随 gateway 提前退出: code={gw_proc.returncode}")
                ok, _ = probe_gateway(gw_port, gw_token)
                if ok:
                    ready = True
                    break
                time.sleep(0.15)
            if not ready:
                raise RuntimeError("伴随 gateway 就绪探活超时")

        soak_env = os.environ.copy()
        soak_env["YQ_TEST_DATABASE_URL"] = soak_url
        soak_env["YQ_SOAK_SECONDS"] = str(args.duration_seconds)
        soak_env["NO_PROXY"] = "127.0.0.1,localhost"
        soak_env.pop("PGPASSWORD", None)
        soak_env.pop("DATABASE_URL", None)

        started_at = shanghai_now_iso()
        t_start = time.monotonic()
        with soak_log_path.open("w", encoding="utf-8") as log_file:
            soak_proc = subprocess.Popen(
                [
                    str(args.soak_bin),
                    "--ignored",
                    "--exact",
                    "stage3_resident_attention_soak",
                    "--nocapture",
                ],
                env=soak_env,
                stdout=log_file,
                stderr=subprocess.STDOUT,
                text=True,
            )

            samples: list[dict[str, Any]] = []
            prev_quiet = 0
            prev_elapsed = 0.0
            next_sample_at = t_start + min(5.0, float(args.interval_seconds))

            while soak_proc.poll() is None:
                now = time.monotonic()
                if now < next_sample_at:
                    time.sleep(min(0.5, next_sample_at - now))
                    continue

                elapsed_s = round(now - t_start, 1)
                soak_m = sample_process(soak_proc.pid) or {}
                try:
                    soak_pg_conns = int(
                        sql(
                            f"SELECT count(*) FROM pg_stat_activity WHERE datname = '{soak_db}';",
                            "postgres",
                        )
                        or "0"
                    )
                    cluster_pg_conns = int(
                        sql("SELECT count(*) FROM pg_stat_activity;", "postgres") or "0"
                    )
                except Exception:
                    soak_pg_conns = -1
                    cluster_pg_conns = -1

                try:
                    row = sql(
                        "SELECT "
                        "COALESCE(SUM(CASE WHEN status='quiet' THEN 1 ELSE 0 END), 0), "
                        "COALESCE(SUM(CASE WHEN status<>'quiet' THEN 1 ELSE 0 END), 0), "
                        "COALESCE(SUM(model_calls), 0) "
                        "FROM cognitive_events;",
                        soak_db,
                    )
                    parts = row.split("|")
                    quiet_count = int(parts[0])
                    non_quiet_count = int(parts[1])
                    model_calls = int(parts[2])
                except Exception:
                    quiet_count = prev_quiet
                    non_quiet_count = 0
                    model_calls = 0

                dt = max(0.1, elapsed_s - prev_elapsed)
                delta_quiet = max(0, quiet_count - prev_quiet)
                interval_tps = round(delta_quiet / dt, 4)
                prev_quiet = quiet_count
                prev_elapsed = elapsed_s

                sample: dict[str, Any] = {
                    "timestamp": shanghai_now_iso(),
                    "elapsed_s": int(round(elapsed_s)),
                    "soak_vm_rss_kb": soak_m.get("vm_rss_kb"),
                    "soak_vm_hwm_kb": soak_m.get("vm_hwm_kb"),
                    "soak_vm_size_kb": soak_m.get("vm_size_kb"),
                    "soak_threads": soak_m.get("threads"),
                    "soak_fd_count": soak_m.get("fd_count"),
                    "soak_pg_conns": soak_pg_conns,
                    "cluster_pg_conns": cluster_pg_conns,
                    "pg_container_mem_mib": sample_container_mem_mib(args.pg_container),
                    "quiet_count": quiet_count,
                    "delta_quiet": delta_quiet,
                    "interval_tps": interval_tps,
                    "non_quiet_count": non_quiet_count,
                    "model_calls": model_calls,
                }

                if gw_proc is not None and gw_port is not None:
                    gw_m = sample_process(gw_proc.pid) or {}
                    gw_ok, gw_ms = probe_gateway(gw_port, gw_token)
                    try:
                        gw_pg_conns = int(
                            sql(
                                f"SELECT count(*) FROM pg_stat_activity WHERE datname = '{gw_db}';",
                                "postgres",
                            )
                            or "0"
                        )
                    except Exception:
                        gw_pg_conns = -1
                    sample.update(
                        gw_vm_rss_kb=gw_m.get("vm_rss_kb"),
                        gw_vm_hwm_kb=gw_m.get("vm_hwm_kb"),
                        gw_threads=gw_m.get("threads"),
                        gw_fd_count=gw_m.get("fd_count"),
                        gw_pg_conns=gw_pg_conns,
                        gw_probe_ok=gw_ok,
                        gw_status_ms=gw_ms,
                    )

                samples.append(sample)
                print(
                    f"[soak t={sample['elapsed_s']}s] rss={sample['soak_vm_rss_kb']}kB "
                    f"fd={sample['soak_fd_count']} thr={sample['soak_threads']} "
                    f"pg={sample['soak_pg_conns']} quiet={quiet_count} (+{delta_quiet}, {interval_tps:.4f}/s) "
                    f"in_flight={non_quiet_count} calls={model_calls}"
                    + (
                        f" | gw_rss={sample.get('gw_vm_rss_kb')}kB gw_fd={sample.get('gw_fd_count')} "
                        f"gw_ok={sample.get('gw_probe_ok')} gw_ms={sample.get('gw_status_ms')}"
                        if gw_proc is not None
                        else ""
                    ),
                    flush=True,
                )
                next_sample_at += float(args.interval_seconds)

            exit_code = soak_proc.wait()
            actual_elapsed = time.monotonic() - t_start
            finished_at = shanghai_now_iso()

        soak_stdout = soak_log_path.read_text(encoding="utf-8", errors="replace")
        parsed_stdout = parse_stage3_output(soak_stdout)

        final_dist_raw = sql(
            "SELECT status, result_code, count(*), COALESCE(SUM(model_calls), 0) "
            "FROM cognitive_events GROUP BY status, result_code ORDER BY status, result_code;",
            soak_db,
        )
        final_dist: list[dict[str, Any]] = []
        final_quiet = 0
        final_non_quiet = 0
        final_calls = 0
        for line in final_dist_raw.splitlines():
            if not line.strip():
                continue
            status, code, cnt, calls = line.split("|")
            cnt_i = int(cnt)
            calls_i = int(calls)
            final_dist.append(
                {"status": status, "result_code": code, "count": cnt_i, "model_calls": calls_i}
            )
            if status == "quiet":
                final_quiet += cnt_i
            else:
                final_non_quiet += cnt_i
            final_calls += calls_i

        summary = summarize_soak_run(
            requested_seconds=args.duration_seconds,
            actual_elapsed_seconds=actual_elapsed,
            exit_code=exit_code,
            parsed_stdout=parsed_stdout,
            final_quiet_rows=final_quiet,
            final_non_quiet_rows=final_non_quiet,
            final_model_calls=final_calls,
            samples=samples,
            gateway_enabled=args.gateway_bin is not None,
        )
        report = {
            "runner": "stage3_soak_runner",
            "started_at": started_at,
            "finished_at": finished_at,
            "soak_db": soak_db,
            "gateway_db": gw_db if args.gateway_bin is not None else None,
            "soak_bin": str(args.soak_bin),
            "gateway_bin": str(args.gateway_bin) if args.gateway_bin is not None else None,
            "interval_seconds": args.interval_seconds,
            "summary": summary,
            "final_distribution": final_dist,
            "soak_stdout": soak_stdout.strip(),
            "samples": samples,
        }
        md = render_markdown_table(samples, gateway_enabled=args.gateway_bin is not None)

        if args.report_out is not None:
            args.report_out.parent.mkdir(parents=True, exist_ok=True)
            args.report_out.write_text(
                json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
            )
        if args.markdown_out is not None:
            args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
            args.markdown_out.write_text(md, encoding="utf-8")

        print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
        return 0 if summary["passed"] else 1
    finally:
        if soak_proc is not None and soak_proc.poll() is None:
            soak_proc.terminate()
            try:
                soak_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                soak_proc.kill()
        if gw_proc is not None and gw_proc.poll() is None:
            gw_proc.terminate()
            try:
                gw_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                gw_proc.kill()
        if not args.keep_db:
            drop_db(soak_db)
            if args.gateway_bin is not None:
                drop_db(gw_db)
        if gw_home is not None:
            shutil.rmtree(gw_home, ignore_errors=True)
        shutil.rmtree(soak_log_path.parent, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
