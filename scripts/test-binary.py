#!/usr/bin/env python3
"""Compile the locked workspace test graph once; dispatch named binaries locally without rebuilding."""
import json
import os
from pathlib import Path
import subprocess
import sys


def prepare(out):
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
    Path(out).write_text(json.dumps(rows))


def run(manifest, args):
    # Accept only the named Cargo targets requested by the test-slim harness.
    if len(args) < 3 or args[0] != "-p" or args[2] not in ("--lib", "--test", "--bin"):
        raise SystemExit("expected -p NAME --lib | --bin NAME | --test NAME, then optional filter")
    pkg, kind = args[1], args[2][2:]
    name = None if kind == "lib" else args[3]
    rest = args[3:] if name is None else args[4:]
    rows = json.loads(Path(manifest).read_text())
    matched = [path for p, k, t, path in rows if p == pkg and k == kind and (name is None or t == name)]
    if len(matched) != 1:
        raise SystemExit(f"missing/ambiguous test binary: {pkg}:{kind}:{name}")
    binary = matched[0]
    selected = subprocess.check_output([binary, *rest, "--ignored", "--list"], text=True)
    if not any(line.endswith(": test") for line in selected.splitlines()):
        raise SystemExit(f"no ignored cases match: {pkg}:{kind}:{name} {rest!r}")
    os.execv(binary, [binary, *rest, "--ignored", "--test-threads=1"])


if __name__ == "__main__":
    if sys.argv[1] == "prepare":
        prepare(sys.argv[2])
    elif sys.argv[1] == "run":
        run(sys.argv[2], sys.argv[3:])
    else:
        sys.exit("expected prepare or run")
