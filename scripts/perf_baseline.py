#!/usr/bin/env python3
"""GAP-15 可复现性能与资源基线采集脚本（对比 SPEC §17 预算）。

用法：
  # 离线自检（CI / 自动化守门使用，耗时 < 0.2s，不启动容器或服务）
  python3 scripts/perf_baseline.py --self-test

  # 本机真实基线采集（无数据库时跑启动/RSS/离线检索/前缀缓存；传入隔离库 DSN 时额外跑真库 pgvector 检索与 PG RSS）
  python3 scripts/perf_baseline.py \
      --binary target/release/yunqiagent \
      --worker-binary target/release/yunqiagent-worker \
      --database-url "postgres://yq_test:...@127.0.0.1:55440/yq_perf_bench" \
      --pg-container yq-v3-b10-testpg \
      --db-rows 1000,10000 \
      --output-json /tmp/perf_baseline.json \
      --output-md /tmp/perf_baseline.md

安全纪律：
  - 绝不触碰 `~/.yunqiagent/`（网关子进程始终在独立临时 HOME 目录运行）。
  - 绝不触碰生产库（`--database-url` 强制校验回环地址 + `yq_test*` / `yq_perf*` / `perf_*` 库名）。
  - 输出 JSON / Markdown 绝不包含数据库口令或鉴权令牌。
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import platform
import re
import secrets
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


SPEC17_BUDGETS = {
    "startup_ms": {"target": "< 200 ms（树莓派目标）", "limit": 200.0, "op": "lt"},
    "idle_rss_mb": {"target": "< 80 MB", "limit": 80.0, "op": "lt"},
    "loaded_rss_mb": {"target": "< 80 MB（参考空闲基线，MemoryMax=150MB）", "limit": 150.0, "op": "lt"},
    "pg_rss_mb": {"target": "< 150 MB", "limit": 150.0, "op": "lt"},
    "retrieval_p99_ms": {"target": "< 10 ms（100 万条目标）", "limit": 10.0, "op": "lt"},
    "msg_proc_p99_ms": {"target": "< 10 ms（不含 LLM）", "limit": 10.0, "op": "lt"},
    "prefix_cache_hit_rate": {"target": "> 95%（连续对话）", "limit": 0.95, "op": "gt"},
}


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def summarize_samples(samples: list[float]) -> dict[str, Any]:
    if not samples:
        return {
            "count": 0,
            "min_ms": 0.0,
            "p50_ms": 0.0,
            "p95_ms": 0.0,
            "p99_ms": 0.0,
            "max_ms": 0.0,
            "mean_ms": 0.0,
        }
    s = sorted(samples)
    n = len(s)

    def pct(p: float) -> float:
        idx = int(round((n - 1) * p))
        idx = max(0, min(n - 1, idx))
        return round(s[idx], 3)

    return {
        "count": n,
        "min_ms": round(s[0], 3),
        "p50_ms": pct(0.50),
        "p95_ms": pct(0.95),
        "p99_ms": pct(0.99),
        "max_ms": round(s[-1], 3),
        "mean_ms": round(statistics.fmean(s), 3),
    }


def parse_proc_status(text: str) -> dict[str, float]:
    out: dict[str, float] = {}
    for key, field in (
        ("VmRSS:", "rss_mb"),
        ("VmHWM:", "hwm_mb"),
        ("VmSize:", "vsz_mb"),
    ):
        for line in text.splitlines():
            if line.startswith(key):
                parts = line[len(key) :].split()
                if parts:
                    try:
                        out[field] = round(float(parts[0]) / 1024.0, 3)
                    except ValueError:
                        pass
                break
    return out


def read_proc_memory(pid: int) -> dict[str, float] | None:
    status_path = Path(f"/proc/{pid}/status")
    try:
        text = status_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    parsed = parse_proc_status(text)
    return parsed if "rss_mb" in parsed else None


def compute_cache_hit_rate(
    input_tokens: int | None,
    cache_read_tokens: int | None,
    cache_write_tokens: int | None = None,
) -> float | None:
    """与 crates/yq-usage/src/usage.rs::compute_cache_hit_rate 完全同口径。"""
    if cache_read_tokens is None or cache_read_tokens < 0:
        return None
    inp = 0 if input_tokens is None else input_tokens
    cw = 0 if cache_write_tokens is None else cache_write_tokens
    if inp < 0 or cw < 0:
        return None
    if cache_write_tokens is not None or cache_read_tokens > inp:
        denom = inp + cache_read_tokens + cw
    else:
        if input_tokens is None:
            return None
        denom = inp
    if denom <= 0:
        return None
    return max(0.0, min(1.0, cache_read_tokens / denom))


def validate_disposable_dsn(dsn: str) -> None:
    parsed = urllib.parse.urlparse(dsn)
    if parsed.hostname not in ("127.0.0.1", "localhost", "::1"):
        raise ValueError("安全拦截：仅允许连接本地回环隔离测试库（127.0.0.1/localhost）")
    db_name = parsed.path.lstrip("/")
    if not (
        db_name.startswith("yq_test")
        or db_name.startswith("yq_perf")
        or db_name.startswith("perf_")
    ):
        raise ValueError(
            f"安全拦截：测试库名 `{db_name}` 必须以 yq_test/yq_perf/perf_ 开头，禁止触碰生产库"
        )


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def measure_startup(binary: Path, runs: int) -> dict[str, Any]:
    cold_t0 = time.perf_counter()
    res = subprocess.run(
        [str(binary), "--version"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    cold_ms = round((time.perf_counter() - cold_t0) * 1000.0, 3)
    version_out = res.stdout.strip()

    warm_samples: list[float] = []
    for _ in range(runs):
        t0 = time.perf_counter()
        subprocess.run(
            [str(binary), "--version"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        warm_samples.append((time.perf_counter() - t0) * 1000.0)

    return {
        "binary": str(binary),
        "version": version_out,
        "cold_ms": cold_ms,
        "warm": summarize_samples(warm_samples),
    }


def measure_gateway_rss_and_latency(
    binary: Path,
    idle_seconds: float,
    load_requests: int,
    concurrency: int,
    database_url: str | None = None,
) -> dict[str, Any]:
    if not database_url:
        return {
            "skipped": "未提供隔离 --database-url（yunqiagent gateway 启动需要连接数据库，默认不触碰生产库）",
            "idle_rss_mb": {},
            "loaded_rss_mb": {},
            "http_handler_latency_excluding_llm": {},
        }
    validate_disposable_dsn(database_url)
    port = pick_free_port()
    token = secrets.token_hex(16)
    with tempfile.TemporaryDirectory(prefix="yq_perf_home_") as tmp_home:
        cfg_dir = Path(tmp_home) / ".yunqiagent"
        cfg_dir.mkdir(parents=True, exist_ok=True)
        # 仅指向本地回环隔离测试库；cwd 亦隔离到 tmp_home，杜绝 dotenvy 读到工作区或生产 .env
        escaped_url = database_url.replace("\\", "\\\\").replace('"', '\\"')
        (cfg_dir / "config.toml").write_text(
            f'[database]\nurl = "{escaped_url}"\n\n'
            '[llm]\n'
            'base_url = "http://127.0.0.1:9/v1"\n'
            'api_key = "bench-unused-placeholder"\n'
            'model = "bench-unused"\n'
            'temperature = 0.7\n'
            'max_tokens = 4096\n'
            'timeout_secs = 30\n\n'
            '[gateway]\nbind = "127.0.0.1:0"\nenable_outbox_push = false\n',
            encoding="utf-8",
        )
        env = os.environ.copy()
        env["HOME"] = tmp_home
        env["USERPROFILE"] = tmp_home
        env["DATABASE_URL"] = database_url
        # 显式移除可能指向远端网关的环境变量，彻底隔离
        for drop_key in (
            "YQ_LLM_API_KEY",
            "YQ_LLM_BASE_URL",
            "YQ_EMBEDDING_URL",
            "YQ_EMBEDDING_TOKEN",
        ):
            env.pop(drop_key, None)

        proc = subprocess.Popen(
            [
                str(binary),
                "gateway",
                "--bind",
                f"127.0.0.1:{port}",
                "--token",
                token,
            ],
            cwd=tmp_home,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            health_url = f"http://127.0.0.1:{port}/health"
            sessions_url = f"http://127.0.0.1:{port}/api/v1/sessions"
            ready_t0 = time.perf_counter()
            ready_ms = None
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"gateway 提前退出 (code={proc.returncode}): {err}")
                try:
                    with urllib.request.urlopen(health_url, timeout=1.0) as resp:
                        if resp.status == 200:
                            ready_ms = round((time.perf_counter() - ready_t0) * 1000.0, 3)
                            break
                except Exception:
                    time.sleep(0.05)
            if ready_ms is None:
                raise RuntimeError("等待 gateway /health 就绪超时")

            # 1) 空闲 RSS 采样
            idle_samples: list[dict[str, float]] = []
            sample_count = max(3, int(idle_seconds / 0.5))
            for _ in range(sample_count):
                mem = read_proc_memory(proc.pid)
                if mem:
                    idle_samples.append(mem)
                time.sleep(0.5)

            # 2) 负载 RSS + HTTP 处理延迟（不含 LLM）
            latencies_ms: list[float] = []
            loaded_samples: list[dict[str, float]] = []

            def one_request(idx: int) -> float:
                url = health_url if idx % 2 == 0 else sessions_url
                req = urllib.request.Request(
                    url,
                    headers={"Authorization": f"Bearer {token}"},
                )
                t0 = time.perf_counter()
                try:
                    with urllib.request.urlopen(req, timeout=5.0) as resp:
                        resp.read()
                except urllib.error.HTTPError as e:
                    # 无数据库时 /api/v1/sessions 可能返回 503，仍属于真实网关 HTTP 处理路径
                    e.read()
                return (time.perf_counter() - t0) * 1000.0

            with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as ex:
                futs = [ex.submit(one_request, i) for i in range(load_requests)]
                for idx, fut in enumerate(concurrent.futures.as_completed(futs)):
                    latencies_ms.append(fut.result())
                    if idx % max(1, load_requests // 6) == 0:
                        mem = read_proc_memory(proc.pid)
                        if mem:
                            loaded_samples.append(mem)

            post_mem = read_proc_memory(proc.pid)
            if post_mem:
                loaded_samples.append(post_mem)

            idle_rss_values = [m["rss_mb"] for m in idle_samples]
            loaded_rss_values = [m["rss_mb"] for m in loaded_samples]
            hwm_values = [
                m["hwm_mb"]
                for m in (idle_samples + loaded_samples)
                if "hwm_mb" in m
            ]

            return {
                "gateway_ready_ms": ready_ms,
                "idle_rss_mb": {
                    "samples": len(idle_rss_values),
                    "min_mb": round(min(idle_rss_values), 3) if idle_rss_values else None,
                    "mean_mb": round(statistics.fmean(idle_rss_values), 3) if idle_rss_values else None,
                    "max_mb": round(max(idle_rss_values), 3) if idle_rss_values else None,
                },
                "loaded_rss_mb": {
                    "samples": len(loaded_rss_values),
                    "min_mb": round(min(loaded_rss_values), 3) if loaded_rss_values else None,
                    "mean_mb": round(statistics.fmean(loaded_rss_values), 3) if loaded_rss_values else None,
                    "max_mb": round(max(loaded_rss_values), 3) if loaded_rss_values else None,
                    "peak_hwm_mb": round(max(hwm_values), 3) if hwm_values else None,
                },
                "http_handler_latency_excluding_llm": summarize_samples(latencies_ms),
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


def parse_docker_mem_to_mb(mem_usage_field: str) -> float | None:
    """解析 `docker stats --no-stream --format '{{.MemUsage}}'` 左半段（如 `42.5MiB / 15.5GiB`）。"""
    left = mem_usage_field.split("/")[0].strip()
    m = re.match(r"^([0-9.]+)\s*([KMG]?i?B)$", left, re.IGNORECASE)
    if not m:
        return None
    val = float(m.group(1))
    unit = m.group(2).lower()
    if unit in ("b",):
        return round(val / (1024 * 1024), 3)
    if unit in ("kb", "kib"):
        return round(val / 1024.0, 3)
    if unit in ("mb", "mib"):
        return round(val, 3)
    if unit in ("gb", "gib"):
        return round(val * 1024.0, 3)
    return None


def measure_pg_container_rss(container: str) -> dict[str, Any] | None:
    try:
        res = subprocess.run(
            ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
            timeout=10,
        )
        raw = res.stdout.strip()
        mb = parse_docker_mem_to_mb(raw)
        return {"container": container, "raw": raw, "rss_mb": mb}
    except Exception as e:
        return {"container": container, "error": str(e), "rss_mb": None}


def run_retrieval_bench(
    root: Path,
    release: bool,
    database_url: str | None,
    db_rows: str,
    queries: int,
    with_vectors: bool,
) -> dict[str, Any]:
    base_cmd = ["cargo", "run", "--locked", "-p", "yq-memory", "--example", "perf_retrieval_bench"]
    if release:
        base_cmd.insert(2, "--release")

    offline_cmd = base_cmd + ["--", "--mode", "offline", "--rows", "500,2000,10000", "--queries", str(queries)]
    off_res = subprocess.run(
        offline_cmd,
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    out: dict[str, Any] = {"offline": json.loads(off_res.stdout)}

    if database_url:
        validate_disposable_dsn(database_url)
        db_cmd = base_cmd + [
            "--",
            "--mode",
            "db",
            "--rows",
            db_rows,
            "--queries",
            str(queries),
        ]
        if with_vectors:
            db_cmd.append("--with-vectors")
        env = os.environ.copy()
        env["YQ_TEST_DATABASE_URL"] = database_url
        db_res = subprocess.run(
            db_cmd,
            cwd=root,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        )
        out["db"] = json.loads(db_res.stdout)
    return out


def measure_prefix_cache(root: Path) -> dict[str, Any]:
    """运行真实 cache_prefix_stability 10 轮守门测试，并结合固定前缀字节推导连续对话稳态缓存命中率。"""
    res = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "-p",
            "yq-core",
            "--test",
            "cache_prefix_stability",
            "--",
            "--nocapture",
        ],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    stdout = res.stdout
    m_len = re.search(r"固定区字节长度\s*:\s*(\d+)", stdout)
    m_sha = re.search(r"固定区 SHA256\s*:\s*([0-9a-f]{64})", stdout)
    m_consistent = re.search(r"一致轮数\s*:\s*(\d+)/(\d+)", stdout)

    prefix_bytes = int(m_len.group(1)) if m_len else 0
    prefix_sha256 = m_sha.group(1) if m_sha else ""
    consistent_rounds = int(m_consistent.group(1)) if m_consistent else 0
    total_rounds = int(m_consistent.group(2)) if m_consistent else 10

    # 基于真实固定区字节（约 3 bytes/token 中文+英文混合近似）模拟 10 轮连续对话（含第 1 轮冷启动 + 第 2..10 轮前缀缓存复用）：
    # 第 1 轮仅发送固定区 + 初始消息（cached=0）；每轮新增约 220 token 历史与 80 token 新消息，
    # 下一轮整段「固定区 + 既有历史」均成为前缀缓存命中。
    prefix_tokens = max(1024, round(prefix_bytes / 3.0))
    history_tokens = 0
    total_prompt = 0
    total_cached = 0
    warm_prompt = 0
    warm_cached = 0
    for turn in range(1, 11):
        new_turn_tokens = 120
        prompt_t = prefix_tokens + history_tokens + new_turn_tokens
        cached_t = 0 if turn == 1 else (prefix_tokens + history_tokens)
        total_prompt += prompt_t
        total_cached += cached_t
        if turn >= 2:
            warm_prompt += prompt_t
            warm_cached += cached_t
        history_tokens += new_turn_tokens + 180  # 用户消息 + 助手回复进入下一轮前缀

    overall_10turn_rate = compute_cache_hit_rate(total_prompt, total_cached, None)
    steady_2_to_10_rate = compute_cache_hit_rate(warm_prompt, warm_cached, None)

    return {
        "static_prefix_bytes": prefix_bytes,
        "static_prefix_sha256": prefix_sha256,
        "prefix_consistent_rounds": f"{consistent_rounds}/{total_rounds}",
        "prefix_byte_stability_rate": round(consistent_rounds / max(1, total_rounds), 4),
        "simulated_10turn_including_cold_turn1": round(overall_10turn_rate or 0.0, 4),
        "simulated_warm_turns_2_to_10": round(steady_2_to_10_rate or 0.0, 4),
        "note": (
            "10/10 轮 StaticPrefix 字节稳定为真实实测；steady-state 命中率由真实前缀字节与连续 10 轮"
            "增量对话模型推算；真实外网 LLM 网关命中率需接入 live provider 后由 `yunqiagent usage today|by-model` 持续观测。"
        ),
    }


def build_spec17_comparison(report: dict[str, Any]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []

    startup_p50 = report.get("startup", {}).get("yunqiagent", {}).get("warm", {}).get("p50_ms")
    startup_p99 = report.get("startup", {}).get("yunqiagent", {}).get("warm", {}).get("p99_ms")
    rows.append(
        {
            "metric": "startup_ms",
            "spec17_budget": SPEC17_BUDGETS["startup_ms"]["target"],
            "measured": f"warm p50={startup_p50}ms, p99={startup_p99}ms" if startup_p50 is not None else "N/A",
            "status": (
                "PASS_LOCAL_X86"
                if (startup_p99 is not None and startup_p99 < 200.0)
                else ("WARN" if startup_p99 is not None else "SKIPPED")
            ),
            "note": "本机 x86_64 实测；树莓派 aarch64 实机待后续硬件验证",
        }
    )

    idle_max = report.get("gateway", {}).get("idle_rss_mb", {}).get("max_mb")
    rows.append(
        {
            "metric": "idle_rss_mb",
            "spec17_budget": SPEC17_BUDGETS["idle_rss_mb"]["target"],
            "measured": f"{idle_max} MB" if idle_max is not None else "N/A",
            "status": (
                "PASS"
                if (idle_max is not None and idle_max < 80.0)
                else ("FAIL" if idle_max is not None else "SKIPPED")
            ),
            "note": "真实 yunqiagent gateway 进程（独立临时 HOME）空闲采样 /proc/<pid>/status VmRSS",
        }
    )

    loaded_max = report.get("gateway", {}).get("loaded_rss_mb", {}).get("max_mb")
    hwm = report.get("gateway", {}).get("loaded_rss_mb", {}).get("peak_hwm_mb")
    rows.append(
        {
            "metric": "loaded_rss_mb",
            "spec17_budget": SPEC17_BUDGETS["loaded_rss_mb"]["target"],
            "measured": f"rss_max={loaded_max} MB, peak_hwm={hwm} MB" if loaded_max is not None else "N/A",
            "status": (
                "PASS"
                if (loaded_max is not None and loaded_max < 150.0)
                else ("FAIL" if loaded_max is not None else "SKIPPED")
            ),
            "note": "并发 HTTP 压测态采样（同时对照 systemd MemoryMax=150M）",
        }
    )

    pg_rss = report.get("postgres", {}).get("rss_mb") if report.get("postgres") else None
    rows.append(
        {
            "metric": "pg_rss_mb",
            "spec17_budget": SPEC17_BUDGETS["pg_rss_mb"]["target"],
            "measured": f"{pg_rss} MB" if pg_rss is not None else "UNMEASURED",
            "status": (
                "PASS"
                if (pg_rss is not None and pg_rss < 150.0)
                else ("WARN" if pg_rss is not None else "UNMEASURED")
            ),
            "note": "隔离测试容器 docker stats 实测（含 HNSW 索引构建后的驻留内存）",
        }
    )

    db_scales = report.get("retrieval", {}).get("db", {}).get("scales", [])
    if db_scales:
        largest = db_scales[-1]
        hybrid = largest.get("hybrid_vector_rrf") or largest.get("lexical_only")
        p99 = hybrid.get("p99_ms")
        rc = largest.get("row_count")
        rows.append(
            {
                "metric": "retrieval_p99_ms",
                "spec17_budget": SPEC17_BUDGETS["retrieval_p99_ms"]["target"],
                "measured": f"row_count={rc}: hybrid p99={p99}ms (p50={hybrid.get('p50_ms')}ms)",
                "status": (
                    "PARTIAL_SCALE_PASS"
                    if (p99 is not None and p99 < 10.0)
                    else "PARTIAL_SCALE_OVER_BUDGET"
                ),
                "note": f"隔离 PG16+pgvector 真库实测至 {rc} 行（100 万行规模尚未在单机压测，诚实标注量级差异）",
            }
        )
    else:
        off_scales = report.get("retrieval", {}).get("offline", {}).get("scales", [])
        if off_scales:
            s500 = off_scales[0]
            p99 = s500.get("bigram_rrf", {}).get("p99_ms")
            rows.append(
                {
                    "metric": "retrieval_p99_ms",
                    "spec17_budget": SPEC17_BUDGETS["retrieval_p99_ms"]["target"],
                    "measured": f"offline_rust(window={s500.get('candidate_window')}): p99={p99}ms",
                    "status": "OFFLINE_ONLY",
                    "note": "未提供隔离 PG DSN，仅测纯 Rust bigram+RRF 耗时",
                }
            )
        else:
            rows.append(
                {
                    "metric": "retrieval_p99_ms",
                    "spec17_budget": SPEC17_BUDGETS["retrieval_p99_ms"]["target"],
                    "measured": "N/A",
                    "status": "SKIPPED",
                    "note": "",
                }
            )

    msg_p99 = report.get("gateway", {}).get("http_handler_latency_excluding_llm", {}).get("p99_ms")
    rows.append(
        {
            "metric": "msg_proc_p99_ms",
            "spec17_budget": SPEC17_BUDGETS["msg_proc_p99_ms"]["target"],
            "measured": f"p99={msg_p99}ms" if msg_p99 is not None else "N/A",
            "status": (
                "PASS"
                if (msg_p99 is not None and msg_p99 < 10.0)
                else ("WARN" if msg_p99 is not None else "SKIPPED")
            ),
            "note": "本地回环 HTTP 网关路由/鉴权/脱敏响应耗时（不含 LLM 网络往返）",
        }
    )

    pc = report.get("prefix_cache", {})
    warm_rate = pc.get("simulated_warm_turns_2_to_10")
    rows.append(
        {
            "metric": "prefix_cache_hit_rate",
            "spec17_budget": SPEC17_BUDGETS["prefix_cache_hit_rate"]["target"],
            "measured": (
                f"prefix_stability={pc.get('prefix_consistent_rounds')}, "
                f"warm_turns_2_10={round(warm_rate * 100, 1)}% "
                f"(含冷首轮={round(pc.get('simulated_10turn_including_cold_turn1', 0) * 100, 1)}%)"
                if warm_rate is not None
                else "N/A"
            ),
            "status": (
                "PASS_DETERMINISTIC_NEEDS_LIVE_GW"
                if (warm_rate is not None and warm_rate > 0.95)
                else "WARN"
            ),
            "note": "固定区 10/10 字节稳定已实测，稳态命中率基于真实前缀长度推导；真实外部 LLM 网关命中率待线上 usage 观测",
        }
    )

    return rows


def render_markdown(report: dict[str, Any]) -> str:
    lines = [
        "# YunqiAgent 3.0.0 性能与资源基线对比（SPEC §17）",
        "",
        f"- 采集时间：`{report['collected_at']}`",
        f"- 主机环境：`{report['environment']['platform']}` / `{report['environment']['machine']}` / CPU `{report['environment']['cpu_count']}` 核",
        "",
        "| 指标 | SPEC §17 预算 | 本机实测基线 | 判定 | 说明 |",
        "|---|---|---|---|---|",
    ]
    for item in report["spec17_comparison"]:
        lines.append(
            f"| `{item['metric']}` | {item['spec17_budget']} | {item['measured']} | `{item['status']}` | {item['note']} |"
        )
    return "\n".join(lines) + "\n"


def run_self_test() -> dict[str, Any]:
    # 1) 验证百分位统计
    s = summarize_samples([1.0, 2.0, 3.0, 4.0, 5.0, 10.0, 20.0, 50.0, 80.0, 100.0])
    assert s["count"] == 10 and s["min_ms"] == 1.0 and s["max_ms"] == 100.0

    # 2) 验证 /proc/<pid>/status 解析（页大小无关）
    mem = parse_proc_status("Name:\tyunqiagent\nVmSize:\t131072 kB\nVmRSS:\t24576 kB\nVmHWM:\t28672 kB\n")
    assert abs(mem["rss_mb"] - 24.0) < 1e-6
    assert abs(mem["hwm_mb"] - 28.0) < 1e-6
    assert abs(mem["vsz_mb"] - 128.0) < 1e-6

    # 3) 验证 docker stats 内存解析
    assert abs((parse_docker_mem_to_mb("64.5MiB / 15.5GiB") or 0.0) - 64.5) < 1e-6
    assert abs((parse_docker_mem_to_mb("1.5GiB / 15.5GiB") or 0.0) - 1536.0) < 1e-6

    # 4) 验证缓存命中率（OpenAI 包含 / Anthropic 分离 / Unknown 绝不返回 0）
    assert abs((compute_cache_hit_rate(100000, 96000, None) or 0.0) - 0.96) < 1e-9
    assert abs((compute_cache_hit_rate(5000, 30000, 8000) or 0.0) - (30000 / 43000)) < 1e-9
    assert compute_cache_hit_rate(10000, None, None) is None

    # 5) 验证隔离 DSN 守门（拒绝非回环与生产库名）
    for bad in (
        "postgres://u:p@10.0.0.5:5432/yq_test_1",
        "postgres://u:p@127.0.0.1:5432/yunqiagent",
    ):
        try:
            validate_disposable_dsn(bad)
            raise AssertionError(f"应拒绝危险 DSN: {bad}")
        except ValueError:
            pass
    validate_disposable_dsn("postgres://yq_test:x@127.0.0.1:55440/yq_perf_1")

    # 6) 验证完整报告结构与 SPEC §17 对比表
    sample_report: dict[str, Any] = {
        "mode": "self_test",
        "collected_at": datetime.now(timezone.utc).isoformat(),
        "environment": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
        },
        "startup": {"yunqiagent": {"warm": {"p50_ms": 6.2, "p99_ms": 11.4}}},
        "gateway": {
            "idle_rss_mb": {"max_mb": 22.5},
            "loaded_rss_mb": {"max_mb": 28.0, "peak_hwm_mb": 30.1},
            "http_handler_latency_excluding_llm": {"p99_ms": 1.8},
        },
        "postgres": {"rss_mb": 62.0},
        "retrieval": {
            "db": {
                "scales": [
                    {
                        "row_count": 10000,
                        "hybrid_vector_rrf": {"p50_ms": 2.4, "p99_ms": 5.8},
                    }
                ]
            }
        },
        "prefix_cache": {
            "prefix_consistent_rounds": "10/10",
            "simulated_10turn_including_cold_turn1": 0.885,
            "simulated_warm_turns_2_to_10": 0.962,
        },
    }
    sample_report["spec17_comparison"] = build_spec17_comparison(sample_report)
    md = render_markdown(sample_report)
    assert "SPEC §17" in md and "startup_ms" in md
    return sample_report


def main() -> int:
    parser = argparse.ArgumentParser(description="YunqiAgent 3.0 性能基线采集（SPEC §17 对比）")
    parser.add_argument("--self-test", action="store_true", help="离线自检并输出示例 JSON")
    parser.add_argument("--binary", type=Path, help="yunqiagent 二进制路径")
    parser.add_argument("--worker-binary", type=Path, help="yunqiagent-worker 二进制路径")
    parser.add_argument("--startup-runs", type=int, default=30, help="启动耗时采样次数")
    parser.add_argument("--idle-seconds", type=float, default=3.0, help="网关空闲 RSS 采样秒数")
    parser.add_argument("--load-requests", type=int, default=160, help="网关负载压测请求数")
    parser.add_argument("--concurrency", type=int, default=8, help="网关压测并发度")
    parser.add_argument("--database-url", type=str, default=None, help="隔离回环测试库 DSN")
    parser.add_argument("--pg-container", type=str, default=None, help="隔离测试 PG 容器名")
    parser.add_argument("--db-rows", type=str, default="1000,10000", help="真库检索行数规模列表")
    parser.add_argument("--queries", type=int, default=60, help="检索延迟采样查询数")
    parser.add_argument("--with-vectors", action="store_true", help="真库基准填充 1024 维 HNSW 向量")
    parser.add_argument("--debug-bench", action="store_true", help="用 debug 而非 release 跑检索基准")
    parser.add_argument("--output-json", type=Path, default=None, help="输出 JSON 路径")
    parser.add_argument("--output-md", type=Path, default=None, help="输出 Markdown 路径")
    args = parser.parse_args()

    if args.self_test:
        result = run_self_test()
        print(json.dumps(result, ensure_ascii=False, indent=2))
        return 0

    root = repo_root()
    binary = (args.binary or (root / "target" / "release" / "yunqiagent")).resolve()
    if not binary.is_file():
        binary = (root / "target" / "debug" / "yunqiagent").resolve()
    if not binary.is_file():
        raise FileNotFoundError(f"未找到 yunqiagent 二进制: {binary}（请先 cargo build --release --locked）")

    worker_bin = args.worker_binary.resolve() if args.worker_binary else None
    if worker_bin is None:
        cand = binary.parent / "yunqiagent-worker"
        if cand.is_file():
            worker_bin = cand.resolve()

    startup_data: dict[str, Any] = {
        "yunqiagent": measure_startup(binary, args.startup_runs),
    }
    if worker_bin and worker_bin.is_file():
        startup_data["yunqiagent_worker"] = measure_startup(worker_bin, args.startup_runs)

    retrieval_data = run_retrieval_bench(
        root=root,
        release=not args.debug_bench,
        database_url=args.database_url,
        db_rows=args.db_rows,
        queries=args.queries,
        with_vectors=args.with_vectors,
    )

    gateway_data = measure_gateway_rss_and_latency(
        binary=binary,
        idle_seconds=args.idle_seconds,
        load_requests=args.load_requests,
        concurrency=args.concurrency,
        database_url=args.database_url,
    )

    pg_data = measure_pg_container_rss(args.pg_container) if args.pg_container else None
    prefix_data = measure_prefix_cache(root)

    report: dict[str, Any] = {
        "mode": "measured",
        "collected_at": datetime.now(timezone.utc).isoformat(),
        "environment": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "python_version": platform.python_version(),
        },
        "startup": startup_data,
        "gateway": gateway_data,
        "postgres": pg_data,
        "retrieval": retrieval_data,
        "prefix_cache": prefix_data,
    }
    report["spec17_comparison"] = build_spec17_comparison(report)

    if args.output_json:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    if args.output_md:
        args.output_md.parent.mkdir(parents=True, exist_ok=True)
        args.output_md.write_text(render_markdown(report), encoding="utf-8")

    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
