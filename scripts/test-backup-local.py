#!/usr/bin/env python3
"""Integration: an open WAL, private snapshot, safe restore, and foreign/occupied paths."""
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
            with sqlite3.connect(src) as c:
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
                with sqlite3.connect(restored) as r:
                    self.assertEqual(r.execute("SELECT val FROM topic").fetchall(), [("before snapshot",)])
                if os.name == "posix":
                    self.assertEqual(backup.stat().st_mode & 0o777, 0o600)

    def test_refuses_foreign_source_without_creating_destination(self):
        with tempfile.TemporaryDirectory() as scratch:
            p = Path(scratch)
            with sqlite3.connect(p / "foreign") as c:
                c.execute("CREATE TABLE untouched (v)")
            self.run_backup(p/"foreign", p/"copy", expected=1)
            self.assertFalse((p/"copy").exists())

    def run_backup(self, src, dst, expected=0):
        r = subprocess.run([sys.executable, str(SCRIPT), str(src), str(dst)], capture_output=True)
        self.assertEqual(r.returncode, expected, r.stderr.decode())


if __name__ == "__main__":
    unittest.main()
