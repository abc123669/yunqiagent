#!/usr/bin/env python3
"""Check resource regressions on the native development CLI; never use timing as a hard gate."""
import json
from pathlib import Path
import subprocess
import sys


def check(target, recall):
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "-p", "yq-local", "-e", "normal,build",
         "--prefix", "none", "--format", "{p}", "--no-dedupe"], text=True)
    packages = {line.strip() for line in tree.splitlines() if line.strip()}
    # Last measured cold graph was 154 packages. A different native OS is checked
    # separately by its own test job, not compared with Linux's artifact size.
    if len(packages) > 154:
        raise ValueError(f"personal active dependency graph: {len(packages)} > 154")
    binary = Path(target) / "yunqiagent-local"
    size = binary.stat().st_size
    if size > 25 * 1024 * 1024:
        raise ValueError(f"personal Linux dev binary: {size} > 25 MiB")
    if recall["persisted_memories"] != 66 or recall["cross_profile_markers"] != 0:
        raise ValueError("wrong or leaking recall fixture")
    if recall["root_database_bytes_after_clean_close"] > 384 * 1024:
        raise ValueError("64-filler/2-profile recall database exceeds 384 KiB")
    print(json.dumps({"active_graph_packages": len(packages), "personal_binary_bytes": size,
                      "cold_recall_database_bytes": recall["root_database_bytes_after_clean_close"]}))


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.platform != "linux":
        raise SystemExit("Run on Linux: check_resource_contracts.py BIN_DIR < recall.json")
    check(sys.argv[1], json.load(sys.stdin))
