#!/usr/bin/env python3
"""Measure a locked native Cargo build, offline, without deleting any target directory."""
import argparse
import json
import os
import platform
from pathlib import Path
import shutil
import signal
import subprocess
import sys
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
    target = args.target_dir.resolve()
    target.mkdir(parents=True, exist_ok=True)
    if bool(list(target.iterdir())) != args.warm:
        p.error('cold build requires an empty target; warm build requires a populated target')
    if args.jobs < 1 or args.min_free_gib <= 0 or args.max_target_gib <= 0:
        p.error('jobs and disk budgets must be positive')
    commit = run('git', 'rev-parse', 'HEAD')
    tree = run('cargo', 'tree', '--locked', '--offline', '-p', args.package, '-e',
               'normal,build', '--prefix', 'none', '--format', '{p}', '--no-dedupe')
    packages = {s.strip() for s in tree.splitlines() if s.strip()}
    environment = {**os.environ, 'CARGO_TARGET_DIR': str(target)}
    cmd = ['cargo', 'build', '--offline', '--locked', '--jobs', str(args.jobs),
           '--profile', args.profile, '-p', args.package, '--bin', args.bin]
    before = unique_size(target)
    if shutil.disk_usage(target).free < args.min_free_gib * 2**30:
        p.error('insufficient free space before start')
    start = time.monotonic()
    child = subprocess.Popen(cmd, env=environment, stdout=sys.stderr, start_new_session=True)
    stopped = None
    max_size = before
    try:
        while child.poll() is None:
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
            max_size = max(max_size, unique_size(target))
            if shutil.disk_usage(target).free < args.min_free_gib * 2**30:
                stopped = 'free-space-floor'
            elif max_size > args.max_target_gib * 2**30:
                stopped = 'target-size-limit'
            if stopped and child.poll() is None:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
                break
    except BaseException:
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGTERM)
        raise
    elapsed = time.monotonic() - start
    output_dir = {'dev': 'debug', 'release': 'release'}.get(args.profile, args.profile)
    binary = target / output_dir / (args.bin + ('.exe' if os.name == 'nt' else ''))
    result = dict(commit=commit, machine=platform.machine(), system=platform.system(),
                  rustc=run('rustc', '-V'), cargo=run('cargo', '-V'), profile=args.profile,
                  cache='warm' if args.warm else 'empty-target/prefetched-registry',
                  package=args.package, binary=args.bin, jobs=args.jobs, command=cmd,
                  seconds=round(elapsed, 3), exit=child.returncode, stopped=stopped,
                  dependency_graph_packages=len(packages),
                  target_before_bytes=before, target_after_bytes=unique_size(target),
                  sampled_peak_target_bytes=max_size,
                  binary_bytes=binary.stat().st_size if binary.exists() else None,
                  build_overrides={k: v for k, v in os.environ.items()
                                   if k.startswith('CARGO_PROFILE_') or
                                   k in ('RUSTFLAGS', 'CARGO_INCREMENTAL', 'RUSTC_WRAPPER')})
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return child.returncode or (1 if stopped else 0)


if __name__ == '__main__':
    raise SystemExit(main())
