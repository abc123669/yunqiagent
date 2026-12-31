"""Linux only: sample actual idle REPLs, summing PSS to avoid double-counting PG shared pages.
Used only by test-slim-postgres.sh, which owns a fresh loopback PostgreSQL cluster.
"""
import json
import os
from pathlib import Path
import pty
import select
import statistics
import subprocess
import sys
import tempfile
import time


def descendants(root):
    # Some Linux sandboxes do not export /proc/PID/task/TID/children, even
    # though status and parent IDs are present. Never turn missing data into zero.
    if not Path(f"/proc/{root}/status").is_file():
        raise RuntimeError("cannot observe benchmark process")
    by_parent = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            raw = (entry / "status").read_text()
        except (OSError, UnicodeDecodeError):
            continue
        match = next((line for line in raw.splitlines() if line.startswith("PPid:")), None)
        if match:
            by_parent.setdefault(int(match.split()[1]), []).append(int(entry.name))
    result = {root}
    stack = [root]
    while stack:
        for pid in by_parent.get(stack.pop(), []):
            if pid not in result:
                result.add(pid)
                stack.append(pid)
    return sorted(result)


def memory(pids):
    rows = {}
    for key in ("Rss", "Pss"):
        total = 0
        for pid in pids:
            rollup = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
            total += int(next(x.split()[1] for x in rollup if x.startswith(key + ":")))
        rows[key + "_KiB"] = total
    return rows


def sample(command, expected, env, cwd, pg_root=None):
    master, slave = pty.openpty()
    proc = subprocess.Popen(command, cwd=cwd, env=env, stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    try:
        seen = b""
        deadline = time.monotonic() + 15
        while expected not in seen:
            if proc.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("REPL did not become ready")
            if select.select([master], [], [], 0.5)[0]:
                seen = (seen + os.read(master, 8192))[-65536:]
        time.sleep(1)
        readings = []
        for _ in range(5):
            app = descendants(proc.pid)
            db = descendants(pg_root) if pg_root is not None else []
            if pg_root is not None and len(db) < 2:
                raise RuntimeError("PostgreSQL process family is not visible")
            reading = memory(app + db)
            if not all(v > 0 for v in reading.values()):
                raise RuntimeError("non-positive result; process memory is not observable")
            readings.append(reading)
            time.sleep(0.2)
        return {k: statistics.median([r[k] for r in readings]) for k in readings[0]}
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        os.close(master)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--personal":
        binary = str(Path(sys.argv[2]).resolve(strict=True))
        with tempfile.TemporaryDirectory(prefix="yq-idle-personal-") as d:
            env = {"PATH": os.environ["PATH"], "HOME": d, "USERPROFILE": d,
                   "YQ_LLM_API_KEY": "fixture", "YQ_LLM_MODEL": "idle-fixture",
                   "YQ_LLM_BASE_URL": "http://127.0.0.1:9/v1", "RUST_LOG": "error"}
            print(json.dumps({"personal_idle": sample(
                [binary, "--db", str(Path(d) / "local.db"), "repl"],
                "你：".encode(), env, d)}, ensure_ascii=False))
        raise SystemExit(0)
    before, after = [str(Path(x).resolve(strict=True)) for x in sys.argv[1:3]]
    pg_pid = int(sys.argv[3])
    with tempfile.TemporaryDirectory(prefix="yq-idle-") as d:
        env = {k: os.environ[k] for k in ("PATH", "DATABASE_URL")}
        env.update(HOME=d, USERPROFILE=d, YQ_LLM_API_KEY="fixture", YQ_LLM_MODEL="idle-fixture",
                   YQ_LLM_BASE_URL="http://127.0.0.1:9/v1", RUST_LOG="error")
        # Private database provided by the harness. No model call is made.
        subprocess.run([before, "migrate"], env=env, cwd=d, stdout=subprocess.DEVNULL, check=True)
        result = {"baseline_REPL_plus_private_Postgres":
                  sample([before, "repl"], "可用命令".encode(), env, d, pg_pid)}
        env.pop("DATABASE_URL")
        result["local_REPL_embedded_SQLite"] = sample([after, "--db", str(Path(d) / "local.db"), "repl"],
                                                      "你：".encode(), env, d)
        print("IDLE_SAMPLE", json.dumps(result, sort_keys=True), flush=True)
