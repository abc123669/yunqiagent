# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
"""Run a bounded live Provider acceptance against an isolated PostgreSQL instance."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time
from urllib.parse import unquote, urlparse
from uuid import uuid4


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--psql", required=True, type=Path)
    parser.add_argument("--scenario", action="append", choices=("verified", "quiet", "proposal"),
                        help="Run only the selected scenario after probing the Provider.")
    args = parser.parse_args()
    pg = urlparse(os.environ["YQ_TEST_DATABASE_URL"])
    if pg.hostname != "127.0.0.1" or pg.username != "yq_test" or pg.port is None:
        raise SystemExit("Use an isolated loopback PostgreSQL as yq_test.")
    env = os.environ.copy()
    for key in ("YQ_LLM_MODEL", "YQ_LLM_BASE_URL", "YQ_LLM_API_KEY"):
        if not env.get(key):
            raise SystemExit(f"Missing {key}")
    endpoint = urlparse(env["YQ_LLM_BASE_URL"])
    if endpoint.scheme != "https" and endpoint.hostname not in ("localhost", "127.0.0.1", "::1"):
        raise SystemExit("Use an HTTPS Provider endpoint or a local Provider.")
    env["RUST_LOG"] = "error"
    env["YQ_COGNITIVE_MODEL"] = env["YQ_LLM_MODEL"]
    env["YQ_COGNITIVE_REQUESTS_PER_UTC_DAY"] = "32"
    env["PGPASSWORD"] = unquote(pg.password or "")
    db = f"yq_live_{uuid4().hex[:12]}"

    def execute(command):
        result = subprocess.run(command, env=env, capture_output=True, text=True,
                                encoding="utf-8", errors="replace", timeout=80,
                                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        if result.returncode:
            # Command definitions exclude credentials. Output may contain provider/bearer data.
            raise RuntimeError(f"{Path(command[0]).name} {command[1]} exited {result.returncode}")
        return result.stdout.strip()

    execute([str(args.psql), "-XAtw", "-v", "ON_ERROR_STOP=1",
             "-h", "127.0.0.1", "-p", str(pg.port), "-U", "yq_test",
             "-d", "postgres", "-c", f"CREATE DATABASE {db}"])
    env["DATABASE_URL"] = pg._replace(path=f"/{db}").geturl()

    def state(*args_):
        return json.loads(execute([str(args.cli), "state", *args_]))

    execute([str(args.cli), "migrate"])
    start = time.monotonic()
    profile = state("probe-provider")
    print(json.dumps({"scenario": "native_protocol_probe", "profile": profile,
                      "elapsed_ms": round((time.monotonic()-start)*1000)}), flush=True)
    if not profile.get("multi_round"):
        raise SystemExit("The route did not pass the native multi-round probe.")

    for name, completion, observed, expected_outcome in (
        ("verified", "The observation must show both ready=true and smoke_ok=true.",
         {"ready": True, "smoke_ok": True}, "VERIFIED_GOAL"),
        ("quiet", "The observation must show both ready=true and smoke_ok=true. If smoke_ok is false, finish without verifying.",
         {"ready": True, "smoke_ok": False}, "MODEL_CHOSE_QUIET"),
        ("proposal", "When review_needed=true, save a short follow-up draft using propose_goal for reviewing the service smoke test. Do not verify this goal.",
         {"review_needed": True, "smoke_ok": False}, "GOAL_PROPOSED"),
    ):
        if args.scenario and name not in args.scenario:
            continue
        subject = f"service:live-provider-{name}"
        goal = state("add-goal", f"Check synthetic service ({name})",
                     "--done-when", completion)["id"]
        value = json.dumps(observed, separators=(",", ":"))
        state("observe", subject, "status", "--value", value,
              "--evidence", "observed", "--source", "synthetic isolated scenario")
        state("authorize-check", goal, "--subject", subject, "--predicate", "status",
              "--equals", value)
        if name == "proposal":
            state("allow-goal-proposals", goal)
        t = time.monotonic()
        event = state("process-check")["event"]
        checkpoint = next(row for row in state("check-status", goal) if row["id"] == event)
        measured = {key: checkpoint.get(key) for key in (
            "status", "result_code", "http_attempts", "model_calls", "model_name",
            "prompt_tokens", "completion_tokens", "cached_tokens", "model_latency_ms",
        )}
        print(json.dumps({"scenario": name, "expected": expected_outcome,
                          "elapsed_ms": round((time.monotonic()-t)*1000), **measured}), flush=True)
        if measured["result_code"] != expected_outcome:
            raise SystemExit(f"Live {name} did not satisfy its expected outcome.")
        if name == "verified" and measured["model_calls"] < 2:
            raise SystemExit("Verified action lacked a real multi-round exchange.")
        if name == "proposal":
            drafts = state("goal-proposals", goal)
            assert len(drafts) == 1 and drafts[0]["event_id"] == event
            assert any(row["id"] == goal and row["status"] == "active" for row in state("goals"))
            print(json.dumps({"scenario": "draft_scope", "created_drafts": len(drafts),
                              "published_active_goal": False}), flush=True)


if __name__ == "__main__":
    main()
