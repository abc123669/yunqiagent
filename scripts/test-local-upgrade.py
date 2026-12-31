#!/usr/bin/env python3
"""v2 → v3 and rollback, using the released personal binaries and disposable user data."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def call(binary, db, *args, ok=True):
    env = {key: os.environ[key] for key in ("SystemRoot", "WINDIR") if key in os.environ}
    env.update(HOME=str(db.parent), USERPROFILE=str(db.parent))
    p = subprocess.run([binary, "--db", db, "--profile", "synthetic", *args],
                       env=env,
                       capture_output=True, text=True, timeout=8)
    if ok != (p.returncode == 0):
        raise RuntimeError(f"unexpected exit {p.returncode}: {p.stderr}")
    return p.stdout + p.stderr


def checksum(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: test-local-upgrade.py OLD_V2_BINARY NEW_V3_BINARY")
    old, new = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    backup_tool = Path(__file__).with_name("backup-local.py")
    with TemporaryDirectory() as tmp:
        live, backup = (Path(tmp) / name for name in ("trial.sqlite", "snapshot.sqlite"))
        fact = "鹿亭的备忘是周三交还旧书"
        call(old, live, "mem", "add", fact)
        subprocess.run([sys.executable, backup_tool, live, backup], check=True,
                       stdout=subprocess.DEVNULL)
        if fact not in call(new, live, "mem", "list"):
            raise ValueError("v3 lost the pre-existing v2 note")
        before = checksum(live)
        if "refusing unknown" not in call(old, live, "mem", "list", ok=False):
            raise ValueError("old reader did not explicitly refuse the new schema")
        if checksum(live) != before:
            raise ValueError("rejected old reader changed the closed v3 database")
        if fact not in call(old, backup, "mem", "list"):
            raise ValueError("old snapshot did not restore the note")
        print("PASS: v2 note retained by v3; old reader rejected v3 unchanged; original snapshot reopened by v2")


if __name__ == "__main__":
    main()
