#!/usr/bin/env python3
"""Make a consistent, private SQLite snapshot (or restore to a NEW local file)."""
import argparse
from contextlib import closing
import math
import os
from pathlib import Path
import sqlite3
import tempfile
import time

APP_ID = 0x59514C43


def require_unused_destination(destination: Path):
    for suffix in ("", "-wal", "-shm", "-journal"):
        if os.path.lexists(str(destination) + suffix):
            raise ValueError("destination or its SQLite sidecar exists; choose an unused name")


def snapshot(source: Path, destination: Path, seconds: float = 300):
    if not math.isfinite(seconds) or seconds <= 0:
        raise ValueError("backup timeout must be finite and positive")
    deadline = time.monotonic() + seconds

    def progress(_status, _remaining, _total):
        if time.monotonic() >= deadline:
            raise ValueError("backup timed out; no snapshot published")

    source = source.resolve(strict=True)
    require_unused_destination(destination)
    with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as origin:
        if origin.execute("PRAGMA application_id").fetchone()[0] != APP_ID:
            raise ValueError("not a YunqiAgent Local database")
        fd, name = tempfile.mkstemp(prefix=".yq-backup-", dir=destination.parent)
        os.close(fd)
        tmp = Path(name)
        try:
            with closing(sqlite3.connect(tmp)) as copy:
                # backup() sees a committed, consistent database including active WAL.
                origin.backup(copy, pages=256, progress=progress)
                if copy.execute("PRAGMA journal_mode=DELETE").fetchone()[0] != "delete":
                    raise ValueError("snapshot retained a separate journal")
                if copy.execute("PRAGMA application_id").fetchone()[0] != APP_ID:
                    raise ValueError("source identity changed during backup")
                if copy.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                    raise ValueError("snapshot integrity check failed")
                if copy.execute("PRAGMA foreign_key_check").fetchone() is not None:
                    raise ValueError("snapshot contains invalid references")
            # Atomic no-replace publication; there is never a partial live destination.
            with tmp.open("rb") as data:
                os.fsync(data.fileno())
            # An orphan WAL/SHM/journal could otherwise become associated with the backup.
            require_unused_destination(destination)
            os.link(tmp, destination)
            if os.name == "posix":
                dfd = os.open(destination.parent, os.O_RDONLY)
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
        finally:
            tmp.unlink(missing_ok=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("source", type=Path)
    p.add_argument("new_destination", type=Path)
    p.add_argument("--timeout-seconds", type=float, default=300,
                   help="bound the backup copy phase (default: 300 seconds)")
    args = p.parse_args()
    try:
        snapshot(args.source, args.new_destination, args.timeout_seconds)
    except (OSError, ValueError, sqlite3.Error) as exc:
        p.exit(1, f"backup: {exc}\n")
    print("Snapshot verified and created; source unchanged.")
