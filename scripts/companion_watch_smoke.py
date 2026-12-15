#!/usr/bin/env python3
"""Real companion watch, crash recovery and target switches in a private PG.

Run as an unprivileged Unix user with PG binaries + pgvector. No DSN argument.
All paths, CLI processes and immediate stops belong to this disposable cluster.
"""
import argparse
import contextlib
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import signal
import subprocess
import time

from continuity_replay import invoke
from isolated_pg import fingerprint as public_rows, isolated_pg
from migration_lineage_smoke import REPEAT_HASH, check, database, history, prefix


def stamp(offset):
    return datetime.fromtimestamp(time.time() + offset, timezone.utc).isoformat(timespec="milliseconds")


def event(label):
    print(stamp(0), label, flush=True)


def command(r, *args, data=""):
    return json.loads(r.command("companion", "--json", *map(str, args), data=data))


def until(process, condition, seconds=15):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        assert process.poll() is None, "watch exited early"
        if condition():
            return
        time.sleep(.08)
    raise TimeoutError("watch did not reach the expected state")


@contextlib.contextmanager
def watch(r):
    env = dict(r.env, DATABASE_URL=r.env["DATABASE_URL"] + "&application_name=WatchTest",
               TOKIO_WORKER_THREADS="2")
    p = subprocess.Popen([r.binary, "companion", "watch", "--seconds", "10"], env=env, cwd=r.tmp,
                         stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=5)


def stop(p):
    p.send_signal(signal.SIGINT)
    out, _ = p.communicate(timeout=3)
    assert p.returncode == 0
    return [json.loads(line) for line in out.splitlines()]


def restart(cluster):
    # Do not accept external clusters, service names or data directories.
    root = Path(cluster.tmp)
    epoch = cluster.sql("SELECT pg_postmaster_start_time()")
    assert Path(cluster.sql("SHOW data_directory")).resolve() == (root / "cluster").resolve()
    invoke(["pg_ctl", "-D", "cluster", "-w", "-m", "immediate", "stop"], cluster.env, root)
    invoke(["pg_ctl", "-D", "cluster", "-w", "-l", str(root / "server.log"), "start"], cluster.env, root)
    assert Path(cluster.sql("SHOW data_directory")).resolve() == (root / "cluster").resolve()
    assert cluster.sql("SELECT pg_postmaster_start_time()") != epoch


@contextlib.contextmanager
def hold_log(r):
    # After inserting a card but before scheduling the next scan, pulse must
    # also write its path log. Block only that insert, not our observer reads.
    p = subprocess.Popen(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", r.db],
                         env=r.env, cwd=r.tmp, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        p.stdin.write("BEGIN; LOCK TABLE companion_path_log IN SHARE MODE; SELECT 42;\n")
        p.stdin.flush()
        assert p.stdout.readline().strip() == "42"
        yield
    finally:
        # An immediate PG stop also disconnects this session.
        p.communicate(timeout=5)


def blocked(r):
    return r.sql("""SELECT count(*) FROM pg_stat_activity WHERE application_name='WatchTest'
        AND datname=current_database() AND state='active' AND wait_event_type='Lock'
        AND query LIKE '%INSERT INTO companion_path_log%'""") == "1"


def reviews(r):
    return r.sql("""SELECT coalesce(string_agg(kind||':'||state,',' ORDER BY id),'-')
        FROM companion_reviews;
        SELECT count(*) FROM companion_path_log WHERE actor='companion';
        SELECT coalesce(string_agg(kind,',' ORDER BY id),'-') FROM companion_inbox""")


def interrupt(cluster):
    r = database(cluster, "interrupted")
    r.command("migrate")
    command(r, "start", "纸上日落", "选封面")
    with hold_log(r), watch(r) as p:
        until(p, lambda: blocked(r))
        t = time.monotonic()
        assert stop(p) == []
        elapsed = time.monotonic() - t
    for _ in range(50):
        if r.sql("SELECT count(*) FROM pg_stat_activity WHERE application_name='WatchTest'") == "0":
            break
        time.sleep(.05)
    else:
        raise TimeoutError("watch session still active")
    assert reviews(r) == "-\n0\n-"
    assert command(r, "pulse")["created"] == 1
    assert reviews(r) == "first_step:ready\n1\nfirst_step"
    event(f"PASS Ctrl-C during blocked log insert: {elapsed:.3f}s, no late commit; fresh pulse created one card")


def recover(cluster):
    r = database(cluster, "recovery")
    r.command("migrate")
    path = command(r, "start", "旧日画册", "核对样本")
    note = command(r, "note", data="关于样本票据，我还要核对蓝色票根。\n")
    due = stamp(6)
    command(r, "add", path["id"], "检查样本编号", "--due", due)
    booked = command(r, "checkin", "plan", note["turn_no"], due)
    event("step and note due " + due)
    with watch(r) as p:
        until(p, lambda: reviews(r) == "next:ready\n1\nnext")
        event(f"watch pid={p.pid}: one next card committed")
        with hold_log(r):
            until(p, lambda: blocked(r))
            assert reviews(r) == "next:ready\n1\n-"
            event("deadline pending inside transaction; next already hidden; PG immediate stop")
            restart(cluster)
        assert reviews(r) == "next:ready\n1\n-"
        assert r.sql("SELECT count(*) FROM companion_pending_checkins WHERE due") == "1"
        event("PG restarted: no partial card/log commit, check-in due independently")
        ready = "next:obsolete,deadline:ready\n2\ndeadline"
        until(p, lambda: reviews(r) == ready)
        assert p.poll() is None
        event(f"same watch pid={p.pid}: deadline committed once")
        p.kill()
        assert p.wait(timeout=5) == -signal.SIGKILL
    restart(cluster)
    card, = command(r, "inbox")
    appointment, = command(r, "checkin", "list")
    assert card["kind"] == "deadline" and appointment["ticket"] == booked["ticket"]
    assert reviews(r) == ready
    # A new path gives positive evidence that the restarted watcher polled.
    command(r, "start", "晚风样张", "核对装订")
    with watch(r) as p:
        until(p, lambda: r.sql("SELECT count(*) FROM companion_inbox") == "2")
        assert sum(row["created"] for row in stop(p)) == 1
    assert reviews(r) == "next:obsolete,deadline:ready,first_step:ready\n3\ndeadline,first_step"
    command(r, "dismiss", card["id"])
    restart(cluster)
    assert command(r, "pulse")["created"] == 0
    assert reviews(r) == "next:obsolete,deadline:dismissed,first_step:ready\n3\nfirst_step"
    assert command(r, "checkin", "list") == [appointment]
    assert not r.sql("SELECT 1 FROM life_reminders UNION ALL SELECT 1 FROM companion_drafts")
    event("PASS watcher kill + second PG restart: one deadline, original check-in, dismissal survives restart")


def fingerprint(r, *, sequences=True):
    return history(r), public_rows(r, sequences=sequences)


def recovered_target(r, before):
    # Immediate recovery can advance PG sequence caches even with no clients.
    # Compare rows across recovery and include sequences before the name swap.
    assert fingerprint(r, sequences=False) == before
    return fingerprint(r)


def switch(cluster, previous, main_sql):
    # The same DSN can resolve to a restored copy after a PostgreSQL outage.
    seed = database(cluster, "seed_db")
    seed.command("migrate")
    command(seed, "start", "合成山路", "挑一张底图")
    cases = {}
    clone = database(cluster, "other_current", seed.db)
    assert check(clone, "companion_3")["next"] is None
    cases["target_changed"] = clone
    future = database(cluster, "other_future", seed.db)
    future.sql("""INSERT INTO _sqlx_migrations VALUES
        (9999,'synthetic future',now(),true,decode(repeat('ab',48),'hex'),0)""")
    check(future, "unknown_version")
    cases["unknown_version"] = future
    old = database(cluster, "other_old")
    if previous:
        invoke([str(previous), "migrate"], old.env, old.tmp)
        invoke([str(previous), "companion", "start", "旧版山路", "检查拍摄日期"], old.env, old.tmp)
    else:
        prefix(old, through=43)
    assert check(old, "companion_3")["verified_through"] == 43
    cases["pending_migration"] = old
    if main_sql:
        other = database(cluster, "other_main")
        prefix(other)
        other.sql("BEGIN;\n" + main_sql + f"""
            INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
            VALUES (29,'life reminder repeat',TRUE,decode('{REPEAT_HASH}','hex'),0); COMMIT;""")
        check(other, "main_repeat_029")
        cases["main_repeat_029"] = other

    with contextlib.ExitStack() as stack:
        running = []
        for i, (reason, incoming) in enumerate(cases.items()):
            r = database(cluster, f"watch_{i}", seed.db)
            before = fingerprint(incoming, sequences=False)
            p = stack.enter_context(watch(r))
            running.append((r, p, incoming, reason, before))
        for r, p, *_ in running:
            until(p, lambda: reviews(r) == "first_step:ready\n1\nfirst_step")
        event(f"{len(cases)} active watchers before PG immediate stop and isolated same-name database switches")
        restart(cluster)
        recovered = {}
        for r, _, incoming, reason, before in running:
            recovered[reason] = recovered_target(incoming, before)
            cluster.sql(f"ALTER DATABASE {r.db} RENAME TO original_{r.db}; ALTER DATABASE {incoming.db} RENAME TO {r.db}")
        for r, p, _, reason, _ in running:
            out, err = p.communicate(timeout=15)
            assert p.returncode == 1 and reason in err, (reason, p.returncode)
            assert r.env["PGPASSWORD"] not in out + err and "合成山路" not in out + err
            assert sum(json.loads(row)["created"] for row in out.splitlines()) == 1
            assert fingerprint(r) == recovered[reason], reason
            event(f"PASS {reason}: rejected before writing to the replacement; original watcher exit 1")


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    parser.add_argument("--previous-043", type=Path, help="trusted older binary to exercise a pending prefix")
    parser.add_argument("--main-158-sql", type=Path, help="exact 982aa4f Git blob for the main lineage")
    args = parser.parse_args()
    main_sql = None
    if args.main_158_sql:
        source = args.main_158_sql.read_bytes()
        if hashlib.sha384(source).hexdigest() != REPEAT_HASH:
            parser.error("expected exact #158 SQL; no cluster created")
        main_sql = source.decode("utf-8")
    previous = args.previous_043.resolve(strict=True) if args.previous_043 else None
    with isolated_pg(args.binary.resolve(strict=True)) as cluster:
        event("isolated PG " + cluster.sql("SHOW server_version"))
        interrupt(cluster)
        recover(cluster)
        switch(cluster, previous, main_sql)
    event("PASS temporary cluster stopped and removed")


if __name__ == "__main__":
    main()
