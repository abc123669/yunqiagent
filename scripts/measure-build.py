#!/usr/bin/env python3
"""Measure a locked native Cargo build on POSIX, offline, without deleting target data."""
import argparse
import hashlib
import json
import math
import os
import platform
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def unique_size(path):
    seen = set()
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            item = Path(root) / name
            try:
                st = item.lstat()
            except FileNotFoundError:  # rustc can rename a file while sampling
                continue
            key = st.st_dev, st.st_ino
            if key not in seen:
                seen.add(key)
                total += st.st_size
    return total


def run(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def find_artifact(messages, binary_name, target):
    """Use Cargo's emitted artifact, never a guessed/stale warm-target filename."""
    found = set()
    finished = False
    for line in messages:
        try:
            event = json.loads(line)
        except ValueError:
            # Cargo's structured stdout may also contain build-script output.
            continue
        if not isinstance(event, dict):
            continue
        if event.get("reason") == "compiler-message":
            rendered = event.get("message", {}).get("rendered")
            if rendered:
                print(rendered, end="", file=sys.stderr)
        elif event.get("reason") == "build-finished":
            finished = event.get("success") is True
        elif (event.get("reason") == "compiler-artifact"
              and event.get("target", {}).get("name") == binary_name
              and "bin" in event.get("target", {}).get("kind", [])
              and event.get("executable")):
            found.add(Path(event["executable"]).resolve())
    if not finished or len(found) != 1:
        return None
    artifact = found.pop()
    if not artifact.is_relative_to(target) or not artifact.is_file():
        return None
    return artifact


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def stop_group(child):
    # The build owns this process group. Reap the child and don't leave rustc jobs running.
    try:
        os.killpg(child.pid, signal.SIGTERM)
    except ProcessLookupError:
        child.wait()
        return
    try:
        child.wait(timeout=10)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.wait()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--target-dir', required=True, type=Path)
    p.add_argument('--package', required=True)
    p.add_argument('--bin', required=True)
    p.add_argument('--jobs', default=3, type=int)
    p.add_argument('--profile', default='dev')
    p.add_argument('--warm', action='store_true', help='use an existing populated target')
    p.add_argument('--min-free-gib', type=float, default=2)
    p.add_argument('--max-target-gib', type=float, default=6)
    args = p.parse_args()
    if os.name != "posix":
        p.error("this benchmark requires POSIX process-group controls; Cargo itself supports Windows")
    if args.jobs < 1 or not all(math.isfinite(value) and value > 0
                               for value in (args.min_free_gib, args.max_target_gib)):
        p.error("jobs and disk budgets must be finite and positive")
    commit = run("git", "rev-parse", "HEAD")
    tracked_dirty = bool(run("git", "status", "--porcelain", "--untracked-files=no"))
    untracked_dirty = bool(run("git", "ls-files", "--others", "--exclude-standard"))
    host = next(line.split(": ", 1)[1] for line in run("rustc", "-vV").splitlines()
                if line.startswith("host: "))
    target = args.target_dir.resolve()
    target.mkdir(parents=True, exist_ok=True)
    if bool(list(target.iterdir())) != args.warm:
        p.error("cold build requires an empty target; warm build requires a populated target")
    before = unique_size(target)
    if before > args.max_target_gib * 2**30:
        p.error("target already exceeds the configured size budget")
    if shutil.disk_usage(target).free < args.min_free_gib * 2**30:
        p.error("insufficient free space before start")
    tree = run("cargo", "tree", "--locked", "--offline", "-p", args.package, "--target", host,
               "-e", "normal,build", "--prefix", "none", "--format", "{p}", "--no-dedupe")
    packages = {s.strip() for s in tree.splitlines() if s.strip()}
    environment = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    cmd = ["cargo", "build", "--offline", "--locked", "--jobs", str(args.jobs),
           "--profile", args.profile, "-p", args.package, "--bin", args.bin,
           "--target", host, "--message-format=json-render-diagnostics"]
    stopped = None
    max_size = before
    with tempfile.TemporaryFile(mode="w+t", encoding="utf-8") as log:
        start = time.monotonic()
        child = subprocess.Popen(cmd, env=environment, stdout=log, start_new_session=True)
        try:
            while child.poll() is None:
                try:
                    child.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
                max_size = max(max_size, unique_size(target))
                if shutil.disk_usage(target).free < args.min_free_gib * 2**30:
                    stopped = "free-space-floor"
                elif max_size > args.max_target_gib * 2**30:
                    stopped = "target-size-limit"
                if stopped and child.poll() is None:
                    stop_group(child)
                    break
        except BaseException:
            if child.poll() is None:
                stop_group(child)
            raise
        elapsed = time.monotonic() - start
        after = unique_size(target)
        max_size = max(max_size, after)
        if max_size > args.max_target_gib * 2**30:
            stopped = stopped or "target-size-limit"
        if shutil.disk_usage(target).free < args.min_free_gib * 2**30:
            stopped = stopped or "free-space-floor"
        log.seek(0)
        binary = find_artifact(log, args.bin, target)
    if child.returncode != 0 or stopped:
        binary = None
    if child.returncode == 0 and not stopped and binary is None:
        stopped = "missing-verified-cargo-artifact"
    result = dict(commit=commit, machine=platform.machine(), system=platform.system(),
                  rustc=run('rustc', '-V'), cargo=run('cargo', '-V'), profile=args.profile,
                  target_triple=host, tracked_dirty=tracked_dirty, untracked_dirty=untracked_dirty,
                  cache='warm' if args.warm else 'empty-target/prefetched-registry',
                  package=args.package, binary=args.bin, jobs=args.jobs, command=cmd,
                  seconds=round(elapsed, 3), exit=child.returncode, stopped=stopped,
                  dependency_graph_packages=len(packages),
                  target_before_bytes=before, target_after_bytes=after,
                  sampled_peak_target_bytes=max_size,
                  target_measurement="logical bytes, unique file IDs",
                  artifact=binary.relative_to(target).as_posix() if binary else None,
                  binary_bytes=binary.stat().st_size if binary else None,
                  binary_sha256=sha256(binary) if binary else None,
                  build_overrides={k: v for k, v in os.environ.items()
                                   if k.startswith('CARGO_PROFILE_') or
                                   k in ('RUSTFLAGS', 'CARGO_INCREMENTAL', 'RUSTC_WRAPPER')})
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return child.returncode or (1 if stopped else 0)


if __name__ == '__main__':
    raise SystemExit(main())
