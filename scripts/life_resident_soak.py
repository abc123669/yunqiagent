#!/usr/bin/env python3
"""Single-span LIFE acceptance or lease recovery, always on disposable loopback PG.

No DB argument, no model, no Worker. See docs/soak-acceptance.md. Journal
records are deliberately whitelisted: never write a DSN, child log or traceback.
"""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import select
import signal
import subprocess as sp
import time
import uuid

from companion_watch_smoke import restart
from continuity_replay import Run
from isolated_pg import dsn, isolated_pg

ROOT = Path(__file__).resolve().parents[1]
SAMPLE = re.compile(rb"stage3 sample: elapsed_ms=(\d+) revision=(\d+)")
TOTAL = re.compile(rb"stage3 soak: elapsed_ms=(\d+) observations=(\d+) model_calls=0")
RECOVERY_SECONDS = 110
# Normal polls are 5 s apart, or 10 s when the reclaim takes a turn.
# Be stricter than the Rust 20 s timeout: long host stalls are not evidence.
GAP_MS = 15_000


class Rejected(Exception):
    pass


def require(condition, code):
    if not condition:
        raise Rejected(code)


class Journal:
    def __init__(self, file):
        self.file = file
        self.run = uuid.uuid4().hex
        self.digest = hashlib.sha256()
        self.start = time.monotonic_ns()

    def emit(self, kind, **data):
        row = dict(run=self.run, kind=kind, unix_ms=time.time_ns() // 1_000_000,
                   mono_ms=(time.monotonic_ns() - self.start) // 1_000_000, **data)
        raw = (json.dumps(row, separators=(",", ":")) + "\n").encode("ascii")
        self.file.write(raw)
        self.file.flush()
        os.fsync(self.file.fileno())
        self.digest.update(raw)


def build():
    result = sp.run(["cargo", "test", "--locked", "-p", "yq-life", "--test",
                     "stage3_soak", "--no-run", "--message-format=json"],
                    cwd=ROOT, capture_output=True, check=True)
    paths = [r["executable"] for r in map(json.loads, result.stdout.splitlines())
             if r.get("target", {}).get("name") == "stage3_soak" and r.get("executable")]
    require(len(paths) == 1, "ambiguous_build")
    return Path(paths[0]).resolve(strict=True)


@contextlib.contextmanager
def managed(command, **kwargs):
    with sp.Popen(command, stderr=sp.DEVNULL, stdout=sp.PIPE, **kwargs) as p:
        try:
            yield p
        finally:
            if p.poll() is None:
                p.kill()
                p.wait(timeout=5)


def resident(db, env, seconds):
    return managed([db.binary, "--exact", "stage3_resident_attention_soak",
                    "--ignored", "--nocapture"], env=dict(env, YQ_SOAK_SECONDS=str(seconds)),
                   cwd=db.tmp, stdin=sp.DEVNULL)


def until(proc, query, failure):
    deadline = time.monotonic() + 12
    while proc.poll() is None and time.monotonic() < deadline:
        result = query()
        if result:
            return result
        time.sleep(.08)
    raise Rejected(failure)


def crash(cluster, db, env, journal):
    """Block the actual evidence read after the durable claim, not the write."""
    with resident(db, env, 35) as p:
        until(p, lambda: db.sql("SELECT to_regclass('public.cognitive_events')")
              and db.sql("SELECT 1 FROM cognitive_events WHERE source='authorization' "
                         "AND status='quiet' AND EXISTS (SELECT 1 FROM cognitive_events "
                         "WHERE source='world_fact' AND fact_revision=1 AND status='queued')"),
              "no_first_observation")
        with managed(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", db.db],
                     cwd=db.tmp, env=db.env, stdin=sp.PIPE) as lock:
            lock.stdin.write(b"BEGIN; LOCK TABLE world_facts IN ACCESS EXCLUSIVE MODE; "
                             b"SELECT pg_backend_pid();\n")
            lock.stdin.flush()
            require(select.select([lock.stdout], [], [], 5)[0], "lock_timeout")
            blocker = int(lock.stdout.readline())
            row = until(p, lambda: db.sql(f"""
                SELECT id,trace_id,(extract(epoch FROM lease_until)*1000000)::bigint
                FROM cognitive_events WHERE source='world_fact' AND fact_revision=1
                  AND status='running' AND attempt=1 AND lease_until>now()
                  AND EXISTS (SELECT 1 FROM pg_stat_activity WHERE usename='yq_test'
                    AND state='active' AND query LIKE '%JOIN world_facts%'
                    AND {blocker}=ANY(pg_blocking_pids(pid)))
                """), "no_blocked_claim")
            event, trace, deadline = row.split("|")
            key = dict(event=str(uuid.UUID(event)), trace=str(uuid.UUID(trace)), due_us=int(deadline))
            journal.emit("blocked", **key)
            p.kill()
            require(p.wait(timeout=5) == -signal.SIGKILL, "not_killed")
            restart(cluster)
        persisted = db.sql("""
            SELECT id,trace_id,(extract(epoch FROM lease_until)*1000000)::bigint
            FROM cognitive_events WHERE source='world_fact' AND fact_revision=1
              AND status='running' AND attempt=1 AND lease_until>now()
            """)
        require(persisted == row, "lost_or_changed_claim")
        journal.emit("restarted", **key)
        return key


def receive(p, journal, seconds):
    """Bounded streaming read, independent of arbitrary test-runner log lines."""
    deadline = time.monotonic() + 45  # startup and initial migrations
    final = None
    count = elapsed = 0
    pending = b""
    while True:
        ready = select.select([p.stdout], [], [], max(0, deadline - time.monotonic()))[0]
        require(ready and time.monotonic() <= deadline, "resident_timeout")
        data = os.read(p.stdout.fileno(), 4096)
        if not data:
            break
        *lines, pending = (pending + data).split(b"\n")
        require(len(pending) < 8192, "unexpected_output")
        for line in lines:
            sample = SAMPLE.fullmatch(line)
            total = TOTAL.fullmatch(line)
            if sample:
                ms, revision = map(int, sample.groups())
                require(not final and revision == count + 1 and 0 < ms - elapsed <= GAP_MS,
                        "non_contiguous_sample")
                count, elapsed = revision, ms
                journal.emit("sample", revision=count, elapsed_ms=elapsed)
                deadline = time.monotonic() + GAP_MS / 1000
            elif total:
                duration, observations = map(int, total.groups())
                require(not final and count and observations == count and duration >= seconds * 1000
                        and 0 < duration - elapsed <= GAP_MS, "invalid_total")
                final = duration
    require(p.wait(timeout=5) == 0 and final, "resident_failed")
    return dict(elapsed_ms=final, observations=count)


def verify(db, claim, observations):
    """Check the underlying ledger independently after the Rust child exits."""
    goals, facts, ticks, retries, invalid, models, http = map(int, db.sql("""
        SELECT count(*) FILTER (WHERE source='authorization'),
               count(*) FILTER (WHERE source='world_fact'),
               count(*) FILTER (WHERE source='life_tick'),
               count(*) FILTER (WHERE attempt=2),
               count(*) FILTER (WHERE status <> 'quiet' OR finished_at IS NULL
                   OR lease_until IS NOT NULL OR attempt NOT IN (1,2)
                   OR result_code IS DISTINCT FROM CASE WHEN source='life_tick'
                       THEN 'LIFE_SKIPPED' ELSE 'NO_MATCHING_CURRENT_EVIDENCE' END),
               sum(model_calls),sum(http_attempts)
        FROM cognitive_events
        """).split("|"))
    extra = int(bool(claim))
    require((goals, facts, retries, invalid, models, http) ==
            (1 + extra, observations + extra, extra, 0, 0, 0), "ledger_mismatch")
    fields = dict(authorizations=goals, facts=facts, scheduled=ticks,
                  retries=retries, model_calls=models, http_attempts=http)
    if claim:
        # These are typed, round-tripped UUIDs and an integer from our own private DB.
        old, trace, due = claim["event"], claim["trace"], claim["due_us"]
        result = db.sql(f"""
            SELECT (extract(epoch FROM finished_at)*1000000)::bigint - {due},
                   (SELECT count(*) FROM cognitive_events WHERE source='world_fact'
                      AND id<>'{old}' AND extract(epoch FROM finished_at)*1000000 < {due})
            FROM cognitive_events WHERE id='{old}' AND source='world_fact'
              AND fact_revision=1 AND attempt=2 AND trace_id<>'{trace}'
            """)
        require(result, "missing_reclaim")
        delay, other = map(int, result.split("|"))
        require(0 <= delay <= 15_000_000 and other > 0, "missed_recovery")
        fields.update(reclaim_delay_us=delay, observations_before_expiry=other)
    return fields


def exercise(journal, seconds, recover):
    binary = build()
    with isolated_pg(binary) as cluster:
        Path(cluster.tmp, ".env").touch()
        secret = secrets.token_hex(32)
        cluster.sql(f"CREATE ROLE yq_test LOGIN PASSWORD '{secret}'; "
                    "CREATE DATABASE yq_soak OWNER yq_test;")
        db = Run(binary, dict(cluster.env, PGOPTIONS="-c statement_timeout=5000"),
                 cluster.tmp, "yq_soak", None)
        db.sql("CREATE EXTENSION vector")
        env = dict(cluster.env, PGUSER="yq_test", PGPASSWORD=secret,
                   YQ_TEST_DATABASE_URL=dsn(cluster.env["PGPORT"], "yq_test", secret, db.db))
        del env["DATABASE_URL"]
        with binary.open("rb") as f:
            digest = hashlib.sha256()
            for block in iter(lambda: f.read(1024 * 1024), b""):
                digest.update(block)
        journal.emit("fixture", executable_sha256=digest.hexdigest(),
                     postgres=db.sql("SHOW server_version_num"),
                     vector=db.sql("SELECT extversion FROM pg_extension WHERE extname='vector'"))
        claim = crash(cluster, db, env, journal) if recover else None
        with resident(db, env, seconds) as p:
            journal.emit("resident", pid=p.pid)
            total = receive(p, journal, seconds)
        journal.emit("exit", **total)
        journal.emit("ledger", **verify(db, claim, total["observations"]))


def inspect(file, *, sealed=True):
    """Replay a single journal; a torn final line, missing seal or extra run fails closed."""
    digest = hashlib.sha256()
    rows = []
    seal = None
    for raw in file:
        require(raw.endswith(b"\n") and len(raw) < 4096, "torn_line")
        row = json.loads(raw)
        require(seal is None, "trailing_data")
        if row["kind"] == "verified":
            seal = row
        else:
            digest.update(raw)
            rows.append(row)
    require(rows and rows[0]["kind"] == "begin" and rows[0]["version"] == 1, "no_begin")
    head = rows[0]
    if sealed:
        if seal is None:
            samples = [row for row in rows if row["kind"] == "sample"]
            state = "failed" if rows[-1]["kind"] == "failed" else "incomplete"
            raise Rejected(f"{state} sample_lines={len(samples)}")
        require(seal["run"] == head["run"] and seal["sha256"] == digest.hexdigest(), "digest")
    else:
        require(seal is None, "already_sealed")
    recover, seconds = head["recover"], head["seconds"]
    require(type(recover) is bool and type(seconds) is int and 10 <= seconds <= 86_400
            and (not recover or seconds == RECOVERY_SECONDS), "invalid_mode")
    prefix = ["begin", "fixture"] + (["blocked", "restarted"] if recover else []) + ["resident"]
    samples = rows[len(prefix):-2]
    require(samples and [row["kind"] for row in rows] ==
            prefix + ["sample"] * len(samples) + ["exit", "ledger"], "phase_order")
    require(all(r["run"] == head["run"] for r in rows), "mixed_runs")
    require(all(a["mono_ms"] <= b["mono_ms"] for a, b in zip(rows, rows[1:])), "clock")
    total, ledger = rows[-2:]
    require(total["observations"] == len(samples) and total["elapsed_ms"] >= seconds * 1000,
            "short_span")
    require(all(r["revision"] == i for i, r in enumerate(samples, 1)), "missing_revision")
    # Three independent timelines: Rust, the observing process and the wall clock.
    # Ignore migrations before the first sample, not a pause during the run.
    longest = 0
    for clock in ("elapsed_ms", "mono_ms", "unix_ms"):
        times = ([0] if clock == "elapsed_ms" else []) + [r[clock] for r in samples] + [total[clock]]
        for a, b in zip(times, times[1:]):
            require(0 < b - a <= GAP_MS, "sample_gap")
            longest = max(longest, b - a)
    for key in ("mono_ms", "unix_ms"):
        span = total[key] - rows[len(prefix) - 1][key]
        require(total["elapsed_ms"] - 100 <= span <= total["elapsed_ms"] + GAP_MS, "span_clock")
    extra = int(recover)
    require(ledger["authorizations"] == 1 + extra and ledger["facts"] == len(samples) + extra
            and ledger["retries"] == extra and ledger["model_calls"] == ledger["http_attempts"] == 0,
            "ledger_count")
    if recover:
        before, after = rows[2:4]
        require(all(before[k] == after[k] for k in ("event", "trace", "due_us"))
                and 80_000 <= before["due_us"] // 1000 - before["unix_ms"] <= 90_000
                and 0 <= ledger["reclaim_delay_us"] <= 15_000_000
                and 0 < ledger["observations_before_expiry"] <= len(samples), "bad_recovery")
    return dict(mode="recovery" if recover else "single", elapsed_ms=total["elapsed_ms"],
                observations=len(samples), max_gap_ms=longest, **{k: ledger[k] for k in (
                    "authorizations", "facts", "scheduled", "retries", "model_calls",
                    "http_attempts", "reclaim_delay_us", "observations_before_expiry") if k in ledger})


def interrupted(*_):
    raise KeyboardInterrupt


def run(path, seconds, recover):
    require(__debug__ and os.name == "posix" and os.getuid() != 0, "need_unprivileged_unix_python")
    signal.signal(signal.SIGTERM, interrupted)
    # Exclusive creation prevents both overwriting and resuming a truncated run.
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600), "w+b") as file:
        journal = Journal(file)
        journal.emit("begin", version=1, seconds=seconds, recover=recover)
        try:
            exercise(journal, seconds, recover)
            file.seek(0)
            inspect(file, sealed=False)
        except (Exception, KeyboardInterrupt) as error:
            file.seek(0, os.SEEK_END)
            reason = str(error) if isinstance(error, Rejected) else type(error).__name__
            journal.emit("failed", error=reason)
            raise
        # Only seal after child exit, independent SQL checks and cluster cleanup.
        journal.emit("verified", sha256=journal.digest.hexdigest())
        file.seek(0)
        return inspect(file)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--seconds", type=int, help="one uninterrupted run (10..86400)")
    mode.add_argument("--recover", action="store_true", help="kill, restart PG and observe a 110 s replacement")
    mode.add_argument("--inspect", type=Path, help="check a journal offline; never resumes it")
    parser.add_argument("--journal", type=Path, help="new file, required except with --inspect")
    args = parser.parse_args()
    if args.inspect is not None:
        if args.journal:
            parser.error("--inspect does not write a journal")
        with args.inspect.open("rb") as file:
            summary = inspect(file)
    else:
        if not args.journal or not (args.recover or 10 <= args.seconds <= 86_400):
            parser.error("provide a new --journal, and --seconds 10..86400 or --recover")
        summary = run(args.journal, RECOVERY_SECONDS if args.recover else args.seconds, args.recover)
    print("VERIFIED", json.dumps(summary))


if __name__ == "__main__":
    try:
        main()
    except (Exception, KeyboardInterrupt) as exc:
        print("NOT VERIFIED", str(exc) if isinstance(exc, Rejected) else type(exc).__name__)
        raise SystemExit(1)
