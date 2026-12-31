#!/usr/bin/env python3
"""Reject changes to migrations from an explicitly selected Git base."""
import argparse
import re
import subprocess
from pathlib import Path


MIGRATIONS = "crates/yq-db/migrations"
FILENAME = re.compile(r"([0-9]+)_.+\.sql")


def git(*args, cwd=None):
    return subprocess.check_output(["git", *args], cwd=cwd, text=True)


def by_version(paths):
    versions = {}
    for path in sorted(paths):
        parsed = FILENAME.fullmatch(Path(path).name)
        if not parsed or int(parsed[1]) < 1:
            raise ValueError(f"invalid migration filename: {path}")
        version = int(parsed[1])
        if version in versions:
            raise ValueError(f"duplicate migration version {version}: {versions[version]}, {path}")
        versions[version] = path
    return versions


def check(base, cwd=None):
    root = Path(git("rev-parse", "--show-toplevel", cwd=cwd).strip())
    commit = git("rev-parse", "--verify", "--end-of-options", f"{base}^{{commit}}", cwd=root).strip()
    old = by_version(path for path in git(
        "ls-tree", "-r", "--name-only", "-z", commit, "--", MIGRATIONS, cwd=root
    ).split("\0") if path.endswith(".sql"))
    if not old:
        raise ValueError(f"base {commit} has no migrations; supply a published repository baseline")
    current = by_version(p.relative_to(root).as_posix()
                         for p in (root / MIGRATIONS).glob("*.sql"))
    changed = {path for path in git(
        "diff", "--name-only", "-z", "--no-renames", "--no-ext-diff",
        commit, "--", MIGRATIONS, cwd=root
    ).split("\0") if path}
    affected = sorted(path for v, path in old.items() if current.get(v) != path or path in changed)
    latest = max(old)
    backdated = [path for v, path in current.items() if v not in old and v <= latest]
    if affected or backdated:
        raise ValueError(f"changed published migrations: {affected}; new versions below base maximum: {backdated}")
    return len(old)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="trusted Git commit or ref containing the published migrations")
    args = parser.parse_args()
    try:
        checked = check(args.base)
    except (ValueError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"migration history check failed: {exc}\n")
    print(f"{checked} published migrations unchanged")
