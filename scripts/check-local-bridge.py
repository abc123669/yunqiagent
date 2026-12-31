"""Prove that the optional service CLI uses exactly the same personal SQLite store."""
from pathlib import Path
import os
import subprocess
import sys
import tempfile


def check(bin_dir):
    service = bin_dir / "yunqiagent"
    personal = bin_dir / "yunqiagent-local"
    with tempfile.TemporaryDirectory(prefix="yq-local-bridge-") as directory:
        root = Path(directory)
        db = root / "bridge.sqlite3"
        env = {"PATH": os.environ["PATH"], "HOME": directory, "USERPROFILE": directory,
               "XDG_CONFIG_HOME": str(root / "config")}
        def invoke(command, profile, *args):
            result = subprocess.run([*map(str, command), "--db", str(db), "--profile", profile, *args],
                                    env=env, cwd=root, timeout=10, check=True, capture_output=True, text=True)
            return result.stdout

        note = "隔离桥接的鹿亭备忘：北岸"
        invoke([service, "local"], "alice", "mem", "add", note)
        if note not in invoke([personal], "alice", "mem", "list"):
            raise ValueError("standalone CLI cannot read service-local memory")
        if note in invoke([personal], "bob", "mem", "list"):
            raise ValueError("service-local memory crossed profiles")
        invoke([personal], "alice", "mem", "forget", "1", "--clear-history")
        if note in invoke([service, "local"], "alice", "mem", "list"):
            raise ValueError("service-local CLI resurrected a forgotten note")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: check-local-bridge.py BIN_DIR_WITH_SERVICE_SQLITE_FEATURE")
    check(Path(sys.argv[1]).resolve())
    print("Optional service/local SQLite write, read, scope and forget round-trip passed")
