#!/usr/bin/env python3
"""Integration: an open WAL, private snapshot, safe restore, and foreign/occupied paths."""
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("backup-local.py")


class BackupTest(unittest.TestCase):
    def test_live_wal_and_nonreplacement(self):
        with tempfile.TemporaryDirectory() as scratch:
            d = Path(scratch)
            src, backup, restored = [d / n for n in ("source", "snapshot", "restore")]
            with closing(sqlite3.connect(src)) as c:
                c.execute("PRAGMA journal_mode=WAL")
                c.execute("PRAGMA wal_autocheckpoint=0")
                c.execute("PRAGMA application_id=0x59514C43")
                c.execute("CREATE TABLE topic(val TEXT)")
                c.execute("INSERT INTO topic VALUES ('before snapshot')")
                c.commit()
                self.assertGreater((d / "source-wal").stat().st_size, 0)
                self.run_backup(src, backup)
                c.execute("INSERT INTO topic VALUES ('after snapshot')")
                c.commit()
                self.run_backup(src, backup, expected=1)
                self.run_backup(backup, restored)
                with closing(sqlite3.connect(restored)) as r:
                    self.assertEqual(r.execute("SELECT val FROM topic").fetchall(), [("before snapshot",)])
                if os.name == "posix":
                    self.assertEqual(backup.stat().st_mode & 0o777, 0o600)

    def test_refuses_foreign_source_without_creating_destination(self):
        with tempfile.TemporaryDirectory() as scratch:
            p = Path(scratch)
            with closing(sqlite3.connect(p / "foreign")) as c:
                c.execute("CREATE TABLE untouched (v)")
            self.run_backup(p/"foreign", p/"copy", expected=1)
            self.assertFalse((p/"copy").exists())

    def test_refuses_orphan_destination_sidecars(self):
        with tempfile.TemporaryDirectory() as scratch:
            d = Path(scratch)
            src, dst = d / "source", d / "destination"
            with closing(sqlite3.connect(src)) as c:
                c.execute("PRAGMA application_id=0x59514C43")
                c.execute("CREATE TABLE topic(val TEXT)")
            for suffix in ("-wal", "-shm", "-journal"):
                sidecar = Path(str(dst) + suffix)
                sidecar.write_bytes(b"unrelated prior database data")
                self.run_backup(src, dst, expected=1)
                self.assertFalse(dst.exists())
                self.assertEqual(sidecar.read_bytes(), b"unrelated prior database data")
                sidecar.unlink()
            self.run_backup(src, dst)

    def test_timeout_is_not_published_and_temporary_files_are_cleaned(self):
        with tempfile.TemporaryDirectory() as scratch:
            d = Path(scratch)
            src, dst = d / "source", d / "destination"
            with closing(sqlite3.connect(src)) as c:
                c.execute("PRAGMA application_id=0x59514C43")
                c.execute("CREATE TABLE topic(val TEXT)")
            self.run_backup(src, dst, "--timeout-seconds", "0.000000001", expected=1)
            self.assertFalse(dst.exists())
            self.assertEqual(list(d.glob(".yq-backup-*")), [])

    def run_backup(self, src, dst, *extra, expected=0):
        r = subprocess.run([sys.executable, str(SCRIPT), str(src), str(dst), *extra],
                           capture_output=True, timeout=15)
        self.assertEqual(r.returncode, expected, r.stderr.decode())


if __name__ == "__main__":
    unittest.main()
