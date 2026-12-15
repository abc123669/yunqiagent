# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
"""Run real Master/Worker binaries on loopback with a controlled TCP outage.

Supports both single-round smoke (default `--rounds 1`) and repeatable long-run soak
(`--rounds N` and/or `--duration-seconds S`), with per-round Master/Worker RSS, FD,
thread, PostgreSQL connection, throughput, and error-rate sampling.
"""

from __future__ import annotations

import argparse
from contextlib import closing
from datetime import datetime, timedelta, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import statistics
import subprocess
import tempfile
import threading
import time
from typing import Any
from urllib.parse import unquote, urlparse
from uuid import uuid4

FLAGS = getattr(subprocess, "CREATE_NO_WINDOW", 0)
SHANGHAI_TZ = timezone(timedelta(hours=8))


def shanghai_now_iso() -> str:
    return datetime.now(SHANGHAI_TZ).isoformat(timespec="seconds")


def parse_proc_status(text: str) -> dict[str, int]:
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
    try:
        status_text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
        metrics = parse_proc_status(status_text)
        metrics["fd_count"] = len(os.listdir(f"/proc/{pid}/fd"))
        return metrics if "vm_rss_kb" in metrics else None
    except OSError:
        return None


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
        head = out.split("/")[0].strip()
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
        }
        factor = factors.get(unit)
        return round(val * factor, 2) if factor is not None else None
    except Exception:
        return None


def summarize_numeric(values: list[int | float]) -> dict[str, Any]:
    if not values:
        return {"count": 0, "min": 0, "max": 0, "avg": 0.0, "first": 0, "last": 0, "delta": 0}
    return {
        "count": len(values),
        "min": min(values),
        "max": max(values),
        "avg": round(statistics.fmean(values), 2),
        "first": values[0],
        "last": values[-1],
        "delta": round(values[-1] - values[0], 2),
    }


def summarize_network_soak(
    *,
    rounds: list[dict[str, Any]],
    total_elapsed_seconds: float,
    requested_rounds: int,
    requested_duration_seconds: int,
) -> dict[str, Any]:
    total = len(rounds)
    passed = sum(1 for r in rounds if r.get("passed"))
    failed = total - passed
    error_rate_pct = round((failed / total) * 100.0, 4) if total > 0 else 100.0
    durations = [r["elapsed_seconds"] for r in rounds if r.get("elapsed_seconds") is not None]
    master_rss = [r["master_vm_rss_kb"] for r in rounds if r.get("master_vm_rss_kb") is not None]
    master_fd = [r["master_fd_count"] for r in rounds if r.get("master_fd_count") is not None]
    master_thr = [r["master_threads"] for r in rounds if r.get("master_threads") is not None]
    worker_rss = [r["worker_vm_rss_kb"] for r in rounds if r.get("worker_vm_rss_kb") is not None]
    worker_fd = [r["worker_fd_count"] for r in rounds if r.get("worker_fd_count") is not None]
    worker_thr = [r["worker_threads"] for r in rounds if r.get("worker_threads") is not None]
    pg_db_conns = [r["pg_db_conns"] for r in rounds if r.get("pg_db_conns") is not None]
    pg_mem = [
        r["pg_container_mem_mib"] for r in rounds if r.get("pg_container_mem_mib") is not None
    ]
    tasks_exercised = sum(int(r.get("tasks_exercised", 0)) for r in rounds if r.get("passed"))

    rounds_per_min = (
        round((passed / total_elapsed_seconds) * 60.0, 3) if total_elapsed_seconds > 0 else 0.0
    )
    tasks_per_min = (
        round((tasks_exercised / total_elapsed_seconds) * 60.0, 3)
        if total_elapsed_seconds > 0
        else 0.0
    )

    meets_30m = total_elapsed_seconds >= 1800.0
    meets_2h = total_elapsed_seconds >= 7200.0
    all_passed = total > 0 and failed == 0

    return {
        "suite": "stage2_network_smoke_soak",
        "passed": all_passed,
        "meets_30m_minimum": meets_30m,
        "meets_2h_target": meets_2h,
        "requested_rounds": requested_rounds,
        "requested_duration_seconds": requested_duration_seconds,
        "total_elapsed_seconds": round(total_elapsed_seconds, 3),
        "total_rounds": total,
        "passed_rounds": passed,
        "failed_rounds": failed,
        "error_rate_pct": error_rate_pct,
        "tasks_exercised": tasks_exercised,
        "throughput_rounds_per_min": rounds_per_min,
        "throughput_tasks_per_min": tasks_per_min,
        "round_elapsed_seconds": summarize_numeric(durations),
        "master_vm_rss_kb": summarize_numeric(master_rss),
        "master_fd_count": summarize_numeric(master_fd),
        "master_threads": summarize_numeric(master_thr),
        "worker_vm_rss_kb": summarize_numeric(worker_rss),
        "worker_fd_count": summarize_numeric(worker_fd),
        "worker_threads": summarize_numeric(worker_thr),
        "pg_db_conns": summarize_numeric(pg_db_conns),
        "pg_container_mem_mib": summarize_numeric(pg_mem),
        "note": "loopback TCP relay drill; does not replace physical two-host disconnect or hardware power-loss acceptance",
    }


def run_self_test() -> int:
    proc = parse_proc_status("VmSize:\t90000 kB\nVmRSS:\t18240 kB\nVmHWM:\t19000 kB\nThreads:\t4\n")
    assert proc == {
        "vm_size_kb": 90000,
        "vm_rss_kb": 18240,
        "vm_hwm_kb": 19000,
        "threads": 4,
    }, proc

    rounds_ok = [
        {
            "round": 1,
            "passed": True,
            "elapsed_seconds": 36.2,
            "tasks_exercised": 3,
            "master_vm_rss_kb": 17000,
            "master_fd_count": 15,
            "master_threads": 16,
            "worker_vm_rss_kb": 7800,
            "worker_fd_count": 11,
            "worker_threads": 16,
            "pg_db_conns": 3,
            "pg_container_mem_mib": 75.5,
        },
        {
            "round": 2,
            "passed": True,
            "elapsed_seconds": 35.8,
            "tasks_exercised": 3,
            "master_vm_rss_kb": 17120,
            "master_fd_count": 15,
            "master_threads": 16,
            "worker_vm_rss_kb": 7820,
            "worker_fd_count": 11,
            "worker_threads": 16,
            "pg_db_conns": 3,
            "pg_container_mem_mib": 76.0,
        },
    ]
    summary = summarize_network_soak(
        rounds=rounds_ok,
        total_elapsed_seconds=1810.0,
        requested_rounds=0,
        requested_duration_seconds=1800,
    )
    assert summary["passed"] is True
    assert summary["passed_rounds"] == 2
    assert summary["failed_rounds"] == 0
    assert summary["error_rate_pct"] == 0.0
    assert summary["meets_30m_minimum"] is True
    assert summary["meets_2h_target"] is False
    assert summary["master_vm_rss_kb"]["delta"] == 120

    summary_fail = summarize_network_soak(
        rounds=rounds_ok + [{"round": 3, "passed": False, "elapsed_seconds": 5.0}],
        total_elapsed_seconds=1815.0,
        requested_rounds=3,
        requested_duration_seconds=0,
    )
    assert summary_fail["passed"] is False
    assert summary_fail["failed_rounds"] == 1
    assert summary_fail["error_rate_pct"] == 33.3333

    print(
        json.dumps(
            {
                "self_test": "passed",
                "checked_at": shanghai_now_iso(),
                "checks": [
                    "parse_proc_status",
                    "summarize_network_soak_pass",
                    "summarize_network_soak_fail",
                    "honest_boundary_below_2h",
                ],
            },
            ensure_ascii=False,
        )
    )
    return 0


class Relay:
    def __init__(self, destination):
        self.destination = destination
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.address = self.listener.getsockname()
        self.lock = threading.Lock()
        self.online = True
        self.sockets = set()
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            with self.lock:
                if not self.online:
                    client.close()
                    continue
                try:
                    upstream = socket.create_connection(self.destination, timeout=3)
                    upstream.settimeout(None)
                except OSError:
                    client.close()
                    continue
                self.sockets.update((client, upstream))
            for src, dst in [(client, upstream), (upstream, client)]:
                threading.Thread(target=self.copy, args=(src, dst), daemon=True).start()

    def copy(self, src, dst):
        try:
            while buf := src.recv(65536):
                dst.sendall(buf)
        except OSError:
            pass
        finally:
            with self.lock:
                for connection in (src, dst):
                    self.close_socket(connection)

    def close_socket(self, connection):
        self.sockets.discard(connection)
        try:
            connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        connection.close()

    def set_online(self, online):
        with self.lock:
            self.online = online
            if not online:
                for connection in list(self.sockets):
                    self.close_socket(connection)

    def close(self):
        self.set_online(False)
        self.listener.close()


def wait_for(label, check, deadline=55):
    until = time.monotonic() + deadline
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.15)
    raise RuntimeError(f"deadline exceeded: {label}")


def execute(args, env=None):
    return subprocess.run(
        args,
        env=env,
        creationflags=FLAGS,
        check=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        timeout=45,
    ).stdout.strip()


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def run_single_round(
    *,
    args: argparse.Namespace,
    server: Any,
    round_index: int,
    shared_fixture_dir: Path | None,
    cleanup_db: bool,
    cleanup_temp: bool,
    quiet: bool,
) -> dict[str, Any]:
    import websocket

    started_at = shanghai_now_iso()
    t0 = time.monotonic()
    live_base = os.environ.get("YQ_LLM_BASE_URL", "").rstrip("/")
    live_model = os.environ.get("YQ_LLM_MODEL", "")
    db = f"yq_network_r{round_index:03d}_{uuid4().hex[:8]}"

    root = Path(tempfile.mkdtemp(prefix=f"yq-stage2-network-r{round_index:03d}-"))
    isolated_home = root / "home"
    isolated_home.mkdir(mode=0o700)

    env = os.environ.copy()
    env["HOME"] = str(isolated_home)
    env["USERPROFILE"] = str(isolated_home)
    env["PGPASSWORD"] = unquote(server.password or "")
    env["DATABASE_URL"] = server._replace(path=f"/{db}").geturl()
    env["RUST_LOG"] = "warn"
    env["NO_PROXY"] = "127.0.0.1,localhost"
    env["no_proxy"] = "127.0.0.1,localhost"

    def sql(statement, database=db):
        return execute(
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
            env,
        )

    def drop_db():
        try:
            sql(
                f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity "
                f"WHERE datname = '{db}' AND pid <> pg_backend_pid();",
                "postgres",
            )
            sql(f"DROP DATABASE IF EXISTS {db};", "postgres")
        except Exception:
            pass

    def log(msg: str) -> None:
        if not quiet:
            print(msg, flush=True)

    sql(f"CREATE DATABASE {db}", "postgres")
    master = worker = None
    provider = None
    relay = None
    token_file = root / "worker.token"
    round_passed = False
    error_message: str | None = None
    master_metrics: dict[str, int] = {}
    worker_metrics: dict[str, int] = {}
    pg_db_conns: int | None = None
    pg_cluster_conns: int | None = None
    tasks_exercised = 0

    try:
        execute([str(args.master), "migrate"], env)
        worker_id = uuid4()
        raw_token = "yqw_" + secrets.token_hex(32)
        digest = hashlib.sha256(raw_token.encode()).hexdigest()
        sql(
            "INSERT INTO distributed_workers(worker_id,display_name,operating_system,architecture,hostname,protocol_version) "
            f"VALUES ('{worker_id}','fault-test','other','test','loopback',2); "
            "INSERT INTO distributed_worker_credentials(worker_id,credential_id,token_hash) "
            f"VALUES ('{worker_id}','{uuid4()}',decode('{digest}','hex'));"
        )

        git = Path(shutil.which("git")).resolve()
        executor_key = "claude-code" if args.live_claude else "codex-cli"
        if args.live_claude:
            installed_claude = shutil.which("claude")
            if not installed_claude:
                raise SystemExit("Claude Code executable not found.")
            fixture_dir = Path(installed_claude).resolve().parent
        elif shared_fixture_dir is not None:
            fixture_dir = shared_fixture_dir
        else:
            fixture_dir = root / "bin"
            fixture_dir.mkdir()
            rustc = shutil.which("rustc")
            fixture_source = Path(__file__).with_name("stage2_executor_fixture.rs")
            fixture = fixture_dir / ("codex.exe" if os.name == "nt" else "codex")
            execute([rustc, str(fixture_source), "-o", str(fixture)], env)

        repo = root / "repository"
        execute([str(git), "init", "-q", str(repo)], env)
        execute(
            [
                str(git),
                "-C",
                str(repo),
                "-c",
                "user.name=Isolated Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
            env,
        )

        token_file.touch(mode=0o600)
        token_file.write_text(raw_token, encoding="ascii")
        state = root / "worker-state"
        state.mkdir(mode=0o700)
        with socket.create_server(("127.0.0.1", 0)) as port_probe:
            master_port = port_probe.getsockname()[1]
        relay = Relay(("127.0.0.1", master_port))
        proxy_host, proxy_port = relay.address
        ws_url = f"ws://{proxy_host}:{proxy_port}"
        to_toml = lambda path: json.dumps(Path(path).as_posix())
        cfg = root / "worker.toml"
        cfg.write_text(
            f"""
worker_id = "{worker_id}"
display_name = "fault-test"
master_url = "{ws_url}"
credential_file = {to_toml(token_file)}
state_directory = {to_toml(state)}
heartbeat_interval_seconds = 3
max_parallel = 1
[[workspaces]]
workspace_id = "isolated-project"
display_name = "Isolated repository"
local_path = {to_toml(repo)}
""".strip(),
            encoding="utf-8",
        )

        # Narrow discovery to the fixture and Git. Other local agent logins are not used.
        worker_env = env.copy()
        worker_env["PATH"] = os.pathsep.join([str(fixture_dir), str(git.parent)])
        if os.name == "nt":
            worker_env["PATH"] += os.pathsep + str(Path(os.environ["SystemRoot"]) / "System32")
        worker_env.pop("DATABASE_URL", None)
        worker_env.pop("YQ_TEST_DATABASE_URL", None)
        worker_env.pop("PGPASSWORD", None)

        def launch(binary, argv, launch_env, name):
            with (root / f"{name}.log").open("wb") as log_f:
                return subprocess.Popen(
                    [str(binary), *argv],
                    cwd=root,
                    env=launch_env,
                    stdout=log_f,
                    stderr=log_f,
                    creationflags=FLAGS,
                )

        master_args = ["master", "--local-only", "--bind", f"127.0.0.1:{master_port}"]
        worker_args = ["run", "--local-only", "--config", str(cfg)]

        def master_ready():
            try:
                with socket.create_connection(("127.0.0.1", master_port), timeout=0.25):
                    return True
            except OSError:
                return False

        calls = []

        class ProviderFixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["content-length"])))
                assert [tool["function"]["name"] for tool in request["tools"]] == ["verify_goal"]
                calls.append(request)
                response = json.dumps(
                    {
                        "model": "local-fixture",
                        "choices": [
                            {
                                "finish_reason": "tool_calls",
                                "message": {
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [
                                        {
                                            "id": "verify-test",
                                            "type": "function",
                                            "function": {"name": "verify_goal", "arguments": "{}"},
                                        }
                                    ],
                                },
                            }
                        ],
                    }
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                self.wfile.write(response)

        if args.live_claude:
            env.update(YQ_COGNITIVE_MODEL=live_model, YQ_COGNITIVE_REQUESTS_PER_UTC_DAY="32")
        else:
            provider = ThreadingHTTPServer(("127.0.0.1", 0), ProviderFixture)
            threading.Thread(target=provider.serve_forever, daemon=True).start()
            env.update(
                YQ_LLM_BASE_URL=f"http://127.0.0.1:{provider.server_port}",
                YQ_LLM_API_KEY="isolated-fixture",
                YQ_LLM_MODEL="local-fixture",
                YQ_COGNITIVE_REQUESTS_PER_UTC_DAY="32",
            )

        def cli(*args_):
            return execute([str(args.master), *args_], env)

        def enqueue(prompt, provider_id=None):
            options = ["--provider", provider_id, "--model", live_model] if provider_id else []
            output = cli(
                "enqueue-task",
                "--workspace",
                "isolated-project",
                "--executor",
                executor_key,
                "--goal",
                prompt,
                "--required-file",
                "proof.txt",
                "--timeout-seconds",
                "100" if provider_id else "60",
                *options,
            )
            return re.search(r"\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b", output).group()

        def markers(task):
            return list((state / "worktrees").glob(f"{task}-*/execution-count.txt"))

        def authorize(task):
            goal = json.loads(
                cli(
                    "state",
                    "add-goal",
                    "Verify isolated proof",
                    "--done-when",
                    "Master independently reports success",
                )
            )["id"]
            cli("state", "authorize-task-result", goal, "--task", task)
            return goal

        def drain_cognition():
            for _ in range(10):
                report = json.loads(cli("state", "process-check"))
                if report["event"] is None:
                    return
            raise AssertionError("fixture created too many cognitive events")

        master = launch(args.master, master_args, env, "master-first")
        wait_for("initial Master listener", master_ready)
        with closing(
            websocket.create_connection(ws_url, timeout=5, http_no_proxy=["127.0.0.1"])
        ) as peer:
            peer.send(
                json.dumps(
                    {
                        "type": "authenticate",
                        "data": {
                            "token": raw_token,
                            "registration": {
                                "protocol_version": 1,
                                "worker_id": str(worker_id),
                                "display_name": "legacy-peer",
                                "os": "windows",
                                "architecture": "x86_64",
                                "hostname": "loopback",
                                "executors": [],
                                "workspaces": [],
                                "labels": [],
                            },
                        },
                    }
                )
            )
            reply = json.loads(peer.recv())
            assert reply == {
                "type": "auth_rejected",
                "data": {"code": "unsupported_protocol_version"},
            }, reply
        log("legacy protocol rejected explicitly")

        worker = launch(args.worker, worker_args, worker_env, "worker-first")
        if args.live_claude:
            wait_for(
                "real Claude registration",
                lambda: sql(
                    "SELECT w.status FROM distributed_workers w JOIN distributed_executors e USING(worker_id) "
                    f"WHERE w.worker_id='{worker_id}' AND e.executor_id='claude-code' AND e.health_state='healthy'"
                )
                == "online",
            )
            profile = root / "live-provider.json"
            profile.write_text(
                json.dumps(
                    {
                        "provider_id": "isolated-longcat-claude",
                        "display_name": "isolated LongCat",
                        "api_base_url": live_base.removesuffix("/v1"),
                        "protocol": "anthropic_messages",
                        "authentication": "api_key",
                        "secret_ref": "env:YQ_LLM_API_KEY",
                        "models": [{"model_id": live_model}],
                        "supported_executors": ["claude-code"],
                        "eligible_workers": [str(worker_id)],
                        "priority": 10,
                        "timeout_seconds": 90,
                        "health": {},
                        "enabled": True,
                    }
                ),
                encoding="utf-8",
            )
            cli("provider-upsert", "--file", str(profile))
            cli(
                "provider-verify",
                "--provider-id",
                "isolated-longcat-claude",
                "--executor",
                "claude-code",
                "--method",
                "live-messages-probe",
                "--notes",
                "isolated HTTPS messages protocol probe",
            )
            marker = "yunqi-distributed-live-proof-v1"
            task = enqueue(
                "In this isolated workspace write only proof.txt containing exactly "
                f"{marker} and a final newline. Do not access other paths or use network tools.",
                "isolated-longcat-claude",
            )
            goal = authorize(task)
            final = {"succeeded", "failed", "needs_review", "cancelled"}
            status = wait_for(
                "real Claude terminal outcome",
                lambda: (
                    value
                    if (value := sql(f"SELECT status FROM distributed_tasks WHERE task_id='{task}'"))
                    in final
                    else None
                ),
                deadline=130,
            )
            evidence = list((state / "worktrees").glob(f"{task}-*/proof.txt"))
            exact = len(evidence) == 1 and evidence[0].read_text(encoding="utf-8") == marker + "\n"
            assert status == "succeeded" and exact, {"task_status": status, "exact_proof": exact}
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='VerificationCompleted'"
                )
                == "1"
            )
            log(
                json.dumps(
                    {
                        "scenario": "real_worker_independent_proof",
                        "executor": executor_key,
                        "exact_proof": exact,
                        "master_verified": True,
                    }
                )
            )
            capability = json.loads(cli("state", "probe-provider"))
            log(json.dumps({"scenario": "worker_followup_provider_probe", **capability}))
            assert capability["multi_round"]
            drain_cognition()
            assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'") == "completed"
            events = json.loads(cli("state", "check-status", goal))
            verified = next(row for row in events if row["result_code"] == "VERIFIED_GOAL")
            assert verified["correlation_id"] == task and verified["model_calls"] >= 2
            log(
                json.dumps(
                    {
                        "scenario": "real_distributed_claude",
                        "model": live_model,
                        "exact_proof": exact,
                        "master_verified": True,
                        "goal_completed": True,
                        "cognitive_calls": verified["model_calls"],
                        "cognitive_prompt_tokens": verified["prompt_tokens"],
                        "cognitive_completion_tokens": verified["completion_tokens"],
                    }
                )
            )
            tasks_exercised = 1
            round_passed = True
        else:
            wait_for(
                "Worker registration with fixture",
                lambda: sql(
                    "SELECT w.status FROM distributed_workers w JOIN distributed_executors e USING(worker_id) "
                    f"WHERE w.worker_id='{worker_id}' AND e.executor_id='codex-cli' AND e.local_auth_available"
                )
                == "online",
            )
            task = enqueue("Run the isolated proof fixture")
            goal = authorize(task)
            try:
                cli(
                    "state",
                    "observe",
                    f"distributed-task:{task}",
                    "outcome",
                    "--value",
                    json.dumps("succeeded"),
                    "--evidence",
                    "observed",
                    "--source",
                    "fixture",
                )
            except subprocess.CalledProcessError as exc:
                assert "published by Master" in exc.stderr
            else:
                raise AssertionError("operator fact write could forge a Master observation")
            cli("state", "transition-goal", goal, "pause")
            wait_for("fixture started and wrote its effect", lambda: markers(task))
            relay.set_online(False)
            stop(master)
            master = None
            journal = state / "outbox" / "events.jsonl"
            wait_for(
                "Worker persisted completion while offline",
                lambda: journal.exists()
                and "agent_process_completed" in journal.read_text(encoding="utf-8"),
            )
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='AgentProcessCompleted'"
                )
                == "0"
            )
            stop(worker)
            worker = None
            log("completion persisted with no Master receipt")

            master = launch(args.master, master_args, env, "master-second")
            wait_for("restarted Master listener", master_ready)
            relay.set_online(True)
            worker = launch(args.worker, worker_args, worker_env, "worker-second")
            wait_for(
                "replayed completion and verification",
                lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{task}'")
                == "succeeded",
            )
            assert len(markers(task)) == 1 and markers(task)[0].read_text().splitlines() == [
                "executed"
            ]
            assert (
                sql(f"SELECT attempt_count FROM distributed_tasks WHERE task_id='{task}'") == "1"
            )
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='AgentProcessCompleted'"
                )
                == "1"
            )
            log("both binaries restarted, one attempt and one effect, verification succeeded")
            drain_cognition()
            assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'") == "paused"
            assert len(calls) == 0
            cli("state", "transition-goal", goal, "resume")
            drain_cognition()
            assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'") == "completed"
            checkpoints = json.loads(cli("state", "check-status", goal))
            assert any(
                row["result_code"] == "VERIFIED_GOAL" and row["correlation_id"] == task
                for row in checkpoints
            )
            assert len(calls) == 1
            log("independent Master verification completed the authorized cognitive goal")

            live = enqueue("running-stop: exercise live cancellation")
            wait_for("live cancellation target started", lambda: markers(live))
            cli("cancel-task", "--task-id", live)
            wait_for(
                "live execution cancelled",
                lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{live}'")
                == "cancelled",
            )
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{live}' AND event_type='ExecutionCancelled'"
                )
                == "1"
            )
            assert not markers(live)[0].with_name("proof.txt").exists()
            log("live cancellation stopped the fixture before its completion effect")

            late = enqueue("offline-stop: exercise cancellation and an outbox receipt")
            cancelled_goal = authorize(late)
            wait_for("offline cancellation target started", lambda: markers(late))
            relay.set_online(False)
            cli("cancel-task", "--task-id", late)
            wait_for(
                "Worker result persisted during the second outage",
                lambda: any(
                    late in line and "agent_process_completed" in line
                    for line in journal.read_text(encoding="utf-8").splitlines()
                ),
            )
            relay.set_online(True)
            wait_for(
                "late successful receipt did not advance cancellation",
                lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{late}'")
                == "cancelled",
            )
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{late}' AND event_type='VerificationCompleted'"
                )
                == "0"
            )
            assert (
                sql(
                    f"SELECT count(*) FROM distributed_task_events WHERE task_id='{late}' AND data->>'root_cause'='execution_receipt'"
                )
                == "1"
            )
            assert markers(late)[0].with_name("proof.txt").exists()
            drain_cognition()
            assert sql(f"SELECT status FROM agent_goals WHERE id='{cancelled_goal}'") == "active"
            assert len(calls) == 1
            log("late result retained evidence of effects and left the cancelled goal open")

            # Sample live Master/Worker & PG metrics while steady-state binaries are still running
            if master is not None and master.poll() is None:
                master_metrics = sample_process(master.pid) or {}
            if worker is not None and worker.poll() is None:
                worker_metrics = sample_process(worker.pid) or {}
            try:
                pg_db_conns = int(
                    sql(
                        f"SELECT count(*) FROM pg_stat_activity WHERE datname = '{db}';",
                        "postgres",
                    )
                    or "0"
                )
                pg_cluster_conns = int(
                    sql("SELECT count(*) FROM pg_stat_activity;", "postgres") or "0"
                )
            except Exception:
                pg_db_conns = None
                pg_cluster_conns = None

            tasks_exercised = 3
            round_passed = True
    except Exception as exc:
        error_message = f"{type(exc).__name__}: {exc}"
        round_passed = False
    finally:
        if provider is not None:
            provider.shutdown()
            provider.server_close()
        if relay is not None:
            relay.close()
        stop(worker)
        stop(master)
        token_file.unlink(missing_ok=True)
        if cleanup_db:
            drop_db()
        if cleanup_temp and round_passed:
            shutil.rmtree(root, ignore_errors=True)
        elif not quiet:
            print(f"local fixture logs: {root}", flush=True)

    elapsed_s = round(time.monotonic() - t0, 3)
    return {
        "round": round_index,
        "started_at": started_at,
        "finished_at": shanghai_now_iso(),
        "elapsed_seconds": elapsed_s,
        "db": db,
        "passed": round_passed,
        "error": error_message,
        "tasks_exercised": tasks_exercised,
        "master_vm_rss_kb": master_metrics.get("vm_rss_kb"),
        "master_vm_size_kb": master_metrics.get("vm_size_kb"),
        "master_threads": master_metrics.get("threads"),
        "master_fd_count": master_metrics.get("fd_count"),
        "worker_vm_rss_kb": worker_metrics.get("vm_rss_kb"),
        "worker_vm_size_kb": worker_metrics.get("vm_size_kb"),
        "worker_threads": worker_metrics.get("threads"),
        "worker_fd_count": worker_metrics.get("fd_count"),
        "pg_db_conns": pg_db_conns,
        "pg_cluster_conns": pg_cluster_conns,
        "pg_container_mem_mib": sample_container_mem_mib(args.pg_container),
    }


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run real Master/Worker loopback TCP outage drill (single round or repeatable soak)."
    )
    parser.add_argument("--master", type=Path, help="Path to yunqiagent binary")
    parser.add_argument("--worker", type=Path, help="Path to yunqiagent-worker binary")
    parser.add_argument("--psql", type=Path, help="Path to psql executable or wrapper")
    parser.add_argument(
        "--live-claude",
        action="store_true",
        help="Run one real Claude Code task with the authorized Provider in the environment.",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=1,
        help="Number of fault-injection rounds to run (default 1; set 0 with --duration-seconds > 0 for duration-bound soak).",
    )
    parser.add_argument(
        "--duration-seconds",
        type=int,
        default=0,
        help="Optional target soak duration in seconds (keep running rounds until elapsed >= this value).",
    )
    parser.add_argument(
        "--pause-between-rounds",
        type=float,
        default=0.0,
        help="Optional pause in seconds between consecutive rounds.",
    )
    parser.add_argument(
        "--report-out",
        type=Path,
        default=None,
        help="Optional JSON report path containing per-round metrics and summary.",
    )
    parser.add_argument(
        "--keep-db",
        action="store_true",
        help="Keep per-round disposable PostgreSQL databases instead of dropping them in soak mode.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep per-round temporary directories even on passed soak rounds.",
    )
    parser.add_argument(
        "--pg-container",
        default=None,
        help="Optional Docker container name for sampling isolated PG container memory.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline self-test verifying metric parsing and soak aggregation without PG.",
    )
    return parser


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()
    if args.self_test:
        return run_self_test()

    if not args.master or not args.worker or not args.psql:
        parser.error("--master, --worker, and --psql are required unless --self-test is set")
    args.master = args.master.resolve()
    args.worker = args.worker.resolve()
    args.psql = args.psql.resolve()
    if args.rounds < 0:
        parser.error("--rounds must be >= 0")
    if args.duration_seconds < 0:
        parser.error("--duration-seconds must be >= 0")
    if args.rounds == 0 and args.duration_seconds == 0:
        parser.error("either --rounds > 0 or --duration-seconds > 0 must be specified")

    live_base = os.environ.get("YQ_LLM_BASE_URL", "").rstrip("/")
    live_model = os.environ.get("YQ_LLM_MODEL", "")
    if args.live_claude and (
        not live_base.startswith("https://")
        or not live_model
        or not os.environ.get("YQ_LLM_API_KEY")
    ):
        raise SystemExit(
            "Live Claude requires the authorized HTTPS Provider, model and key in the process environment."
        )
    server = urlparse(os.environ["YQ_TEST_DATABASE_URL"])
    if server.hostname != "127.0.0.1" or server.username != "yq_test" or server.port is None:
        raise SystemExit("Use a disposable loopback PostgreSQL cluster as yq_test")

    soak_mode = args.rounds != 1 or args.duration_seconds > 0
    cleanup_db = (not args.keep_db) and soak_mode
    cleanup_temp = (not args.keep_temp) and soak_mode

    shared_fixture_root: Path | None = None
    shared_fixture_dir: Path | None = None
    if not args.live_claude and soak_mode:
        shared_fixture_root = Path(tempfile.mkdtemp(prefix="yq-stage2-shared-fixture-"))
        shared_fixture_dir = shared_fixture_root / "bin"
        shared_fixture_dir.mkdir()
        rustc = shutil.which("rustc")
        fixture_source = Path(__file__).with_name("stage2_executor_fixture.rs")
        fixture = shared_fixture_dir / ("codex.exe" if os.name == "nt" else "codex")
        execute([rustc, str(fixture_source), "-o", str(fixture)], os.environ.copy())

    started_at = shanghai_now_iso()
    suite_t0 = time.monotonic()
    results: list[dict[str, Any]] = []
    round_index = 0

    try:
        while True:
            if args.rounds > 0 and round_index >= args.rounds:
                if args.duration_seconds == 0 or (time.monotonic() - suite_t0) >= args.duration_seconds:
                    break
            if args.rounds == 0 and args.duration_seconds > 0 and (time.monotonic() - suite_t0) >= args.duration_seconds:
                break
            if args.rounds > 0 and args.duration_seconds > 0 and round_index >= args.rounds:
                break

            round_index += 1
            res = run_single_round(
                args=args,
                server=server,
                round_index=round_index,
                shared_fixture_dir=shared_fixture_dir,
                cleanup_db=cleanup_db,
                cleanup_temp=cleanup_temp,
                quiet=soak_mode,
            )
            results.append(res)
            elapsed_total = round(time.monotonic() - suite_t0, 1)
            if soak_mode:
                status_tag = "PASS" if res["passed"] else f"FAIL({res['error']})"
                print(
                    f"[network-soak round={round_index} total={elapsed_total}s] {status_tag} "
                    f"dur={res['elapsed_seconds']}s master_rss={res['master_vm_rss_kb']}kB "
                    f"master_fd={res['master_fd_count']} worker_rss={res['worker_vm_rss_kb']}kB "
                    f"worker_fd={res['worker_fd_count']} pg={res['pg_db_conns']} "
                    f"pg_mem={res['pg_container_mem_mib']}MiB",
                    flush=True,
                )
            elif not res["passed"]:
                raise RuntimeError(res["error"] or "stage2_network_smoke round failed")

            if args.duration_seconds > 0 and (time.monotonic() - suite_t0) >= args.duration_seconds:
                if args.rounds == 0 or round_index >= args.rounds:
                    break
                break
            if args.rounds > 0 and args.duration_seconds == 0 and round_index >= args.rounds:
                break
            if args.pause_between_rounds > 0:
                time.sleep(args.pause_between_rounds)
    finally:
        if shared_fixture_root is not None:
            shutil.rmtree(shared_fixture_root, ignore_errors=True)

    total_elapsed = time.monotonic() - suite_t0
    summary = summarize_network_soak(
        rounds=results,
        total_elapsed_seconds=total_elapsed,
        requested_rounds=args.rounds,
        requested_duration_seconds=args.duration_seconds,
    )
    report = {
        "started_at": started_at,
        "finished_at": shanghai_now_iso(),
        "master_bin": str(args.master),
        "worker_bin": str(args.worker),
        "summary": summary,
        "rounds": results,
    }
    if args.report_out is not None:
        args.report_out.parent.mkdir(parents=True, exist_ok=True)
        args.report_out.write_text(
            json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
    if soak_mode:
        print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return 0 if summary["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
