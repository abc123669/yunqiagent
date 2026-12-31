#!/usr/bin/env python3
"""Compile the locked workspace test graph once; dispatch named binaries locally without rebuilding."""
import json
import re
import os
from pathlib import Path
import subprocess
import sys


def prepare():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]))
    names = {p["id"]: p["name"] for p in metadata["packages"]}
    pro = subprocess.Popen(["cargo", "test", "--workspace", "--locked", "--no-run",
                            "--message-format=json-render-diagnostics"],
                           stdout=subprocess.PIPE, text=True)
    rows = []
    for line in pro.stdout:
        item = json.loads(line)
        if item.get("reason") != "compiler-artifact" or not item.get("executable"):
            continue
        if not item["profile"]["test"] or item["package_id"] not in names:
            continue
        t = item["target"]
        rows.append([names[item["package_id"]], t["kind"][0], t["name"], item["executable"]])
    if pro.wait() != 0:
        raise SystemExit(pro.returncode)
    if not rows:
        raise SystemExit("no test artifacts produced")
    return rows


EXTERNAL = {
    ("yq-hub", "lib", "yq_hub", "adapters::opencode::tests::live_health_round_trip"),
    ("yq-hub", "lib", "yq_hub", "adapters::dsh::windows_tests::windows_desktop_launcher_runs_real_headless_task_from_environment"),
}


def inventory(rows):
    cases = {}
    for pkg, kind, target, binary in rows:
        listing = subprocess.check_output([binary, "--ignored", "--list"], text=True, timeout=30)
        for line in listing.splitlines():
            if line.endswith(": test"):
                key = (pkg, kind, target, line.removesuffix(": test"))
                if key in cases:
                    raise ValueError(f"duplicate test: {key}")
                if key not in EXTERNAL:
                    cases[key] = binary
    return cases


def plan(cases, lines, suite):
    expected = {}
    for line in lines:
        label, pkg, kind, target, name = line.split()
        key = (pkg, kind, target, name)
        if key in expected:
            raise ValueError(f"duplicate case: {key}")
        expected[key] = label
    if cases.keys() != expected.keys():
        raise ValueError(f"unassigned: {cases.keys()-expected.keys()}, missing: {expected.keys()-cases.keys()}")
    selected = [(cases[key], key[-1]) for key, label in expected.items()
                if suite in ("all", label)
                or (suite == "legacy" and label.startswith("legacy_"))
                or (suite == "extended" and label.startswith("extra_"))]
    if not selected:
        raise ValueError(f"empty suite: {suite}")
    return selected


def run(suite):
    env = os.environ
    if env.get("PGHOST") != "127.0.0.1" or env.get("PGUSER") != "yq_test":
        raise SystemExit("requires disposable local PostgreSQL as yq_test")
    lines = Path(__file__).with_suffix(".cases").read_text().splitlines()
    tests = plan(inventory(prepare()), lines, suite)
    for i, (binary, name) in enumerate(tests, 1):
        db = f"yq_case_{i}"
        print(f"[{i}/{len(tests)}] {name}", flush=True)
        subprocess.run(["createdb", db], check=True, timeout=30)
        url = f"postgres://yq_test:{env['PGPASSWORD']}@127.0.0.1:{env['PGPORT']}/{db}"
        result = subprocess.run(
            [binary, "--ignored", "--exact", name, "--test-threads=1"],
            env=dict(env, YQ_TEST_DATABASE_URL=url, YQ_SOAK_SECONDS="12", PATH="/usr/bin:/bin"),
            text=True, stdout=subprocess.PIPE, timeout=180)
        if result.returncode or not re.search(r"^test result: ok\. 1 passed;", result.stdout, re.M):
            raise SystemExit(f"{name} did not pass exactly once\n{result.stdout}")
    print(f"{len(tests)} isolated PostgreSQL cases passed")


if __name__ == "__main__":
    run(sys.argv[1])
