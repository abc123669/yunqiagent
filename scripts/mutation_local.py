#!/usr/bin/env python3
"""Run a bounded source-mutation smoke check against two real CLI contracts."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tarfile
import tempfile
import time


MUTATIONS = [
    {
        "name": "skip_report_approval",
        "path": "crates/yq-local/src/task.rs",
        "original": 'ensure!(task.state == "approved", "任务没有有效人工批准");',
        "mutant": 'ensure!(task.state != "cancelled", "任务没有有效人工批准");',
        "test": "model_proposed_report_requires_human_approval_and_verifies_actual_sources_after_restart",
        "failure": 'assertion failed: !run(&db, "alice", &["task", "run", "1"]).status.success()',
    },
    {
        "name": "skip_stale_generation_fence",
        "path": "crates/yq-local/src/store.rs",
        "original": "generation(&tx, profile)? == expected.generation && last == expected.last_turn",
        "mutant": "last == expected.last_turn",
        "test": "forget_during_model_request_rejects_stale_reply_and_invalid_finish_is_not_saved",
        "failure": "assertion failed: !reply.status.success() && reply.stdout.is_empty()",
    },
]


def cargo_test(source, target, test, jobs, timeout, offline):
    command = ["cargo", "test", "--locked", "-p", "yq-local", "--test", "local_cli",
               "--jobs", str(jobs)]
    if offline:
        command.append("--offline")
    if test:
        command.append(test)
    command += ["--", "--test-threads=1"]
    if test:
        command.append("--exact")
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    proc = subprocess.Popen(command, cwd=source, env=env, start_new_session=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        output, _ = proc.communicate(timeout=timeout)
    except BaseException:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
        raise
    return proc.returncode, output


def verify_killed(code, out, case):
    if code == 0:
        raise ValueError(f"{case['name']}: SURVIVED\n{out}")
    if (f"test {case['test']} ... FAILED" not in out or
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;" not in out or
            case["failure"] not in out):
        raise ValueError(f"{case['name']}: invalid mutation evidence (compile/other failure)\n{out}")


def one_mutation(source, target, case, jobs, timeout, offline):
    path = source / case["path"]
    original = path.read_bytes()
    anchor, replacement = case["original"].encode(), case["mutant"].encode()
    if original.count(anchor) != 1:
        raise ValueError(f"{case['name']}: mutation anchor drifted")
    try:
        path.write_bytes(original.replace(anchor, replacement, 1))
        code, out = cargo_test(source, target, case["test"], jobs, timeout, offline)
    finally:
        path.write_bytes(original)
    verify_killed(code, out, case)
    return {"mutation": case["name"], "status": "killed", "test": case["test"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", type=int, choices=range(1, 4), default=3)
    parser.add_argument("--timeout", type=int, choices=range(1, 601), default=300,
                        metavar="1..600", help="seconds per Cargo invocation")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--target-dir", type=Path, help="dedicated existing empty target directory")
    args = parser.parse_args()
    started = time.monotonic()
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    with tempfile.TemporaryDirectory(prefix="yq-mutations-") as scratch:
        root = Path(scratch)
        source = root / "source"
        source.mkdir()
        archive = root / "source.tar"
        with archive.open("wb") as out:
            subprocess.run(["git", "archive", "--format=tar", revision], stdout=out, check=True)
        with tarfile.open(archive) as tar:
            tar.extractall(source, filter="data")

        target = args.target_dir.resolve() if args.target_dir else root / "target"
        target.mkdir(parents=True, exist_ok=True)
        if any(target.iterdir()):
            raise ValueError("mutation target must be empty; keep it separate from release builds")

        code, out = cargo_test(source, target, None, args.jobs, args.timeout, args.offline)
        if code or "test result: ok." not in out or "0 passed;" in out:
            raise ValueError(f"baseline CLI tests failed\n{out}")
        results = [one_mutation(source, target, case, args.jobs, args.timeout, args.offline)
                   for case in MUTATIONS]
        code, out = cargo_test(source, target, None, args.jobs, args.timeout, args.offline)
        if code or "test result: ok." not in out or "0 passed;" in out:
            raise ValueError(f"restored CLI tests failed\n{out}")
        print(json.dumps({"commit": revision, "mutations": results,
                          "seconds": round(time.monotonic() - started, 2),
                          "scope": "two source mutants, not whole-project mutation coverage"}))


if __name__ == "__main__":
    main()
