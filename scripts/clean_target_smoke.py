#!/usr/bin/env python3
"""Exercise restore against idle, busy, occupied, and unmigrated targets.

Only creates local scratch databases inside isolated_pg. No external DSNs.
"""
import argparse
import concurrent.futures
import contextlib
import json
from pathlib import Path
import re
import subprocess

from isolated_pg import isolated_pg
from migration_lineage_smoke import database


def fingerprint(r):
    """Compare all synthetic public data, history and sequence states, not files."""
    names = r.sql("""SELECT relname FROM pg_class
        WHERE relnamespace='public'::regnamespace AND NOT relispartition
        AND relkind IN ('r','p','S') ORDER BY relname""").splitlines()
    assert all(re.fullmatch('[a-z0-9_]+', name) for name in names)
    values = r.sql(";\n".join(
        f"SELECT md5(coalesce(jsonb_agg(t ORDER BY to_jsonb(t)::text)::text,'[]')) "
        f"FROM (SELECT * FROM public.{name}) t" for name in names))
    return names, values


@contextlib.contextmanager
def busy(r):
    p = subprocess.Popen(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", r.db],
                         env=r.env, cwd=r.tmp, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        p.stdin.write("BEGIN; LOCK TABLE life_rhythm IN ROW EXCLUSIVE MODE; SELECT 42;\n")
        p.stdin.flush()
        assert p.stdout.readline().strip() == "42"
        yield
    finally:
        p.communicate("ROLLBACK;\n", timeout=5)


def exercise(cluster):
    original = database(cluster, "original")
    original.command("migrate")
    original.command("companion", "start", "候鸟手册", "合成手帐地图")
    original.command("companion", "vault", "key", "private.yqvault-key")
    args = ["private.yqvault", "--key", "private.yqvault-key"]
    original.command("companion", "vault", "seal", *args)
    code = json.loads(original.command("companion", "--json", "vault", "inspect", *args))["confirm"]

    def restore(r, confirm=code):
        p = subprocess.run([r.binary, "companion", "--json", "vault", "restore", *args,
                            "--confirm", confirm], env=r.env, cwd=r.tmp, capture_output=True,
                           text=True, timeout=15)
        assert p.returncode in (0, 1)
        assert not any(t in p.stdout + p.stderr for t in
                       ("合成手帐地图", "合成旧库人设", r.env["PGPASSWORD"]))
        return p.returncode == 0 and json.loads(p.stdout)["restored"]

    fresh = database(cluster, "fresh")
    assert not restore(fresh, "bad") and not restore(fresh)
    assert not fresh.sql("SELECT to_regclass('_sqlx_migrations')")
    fresh.command("migrate")
    print("PASS neither an invalid nor a valid file confirmation can initialize the target")
    for name, statement in (
        ("persona", "INSERT INTO actor_persona_state(session_key) VALUES ('合成旧库人设')"),
        ("rhythm", "INSERT INTO life_rhythm(key,value,origin) VALUES ('quiet_hours','[]','user_set')"),
        ("usage", "INSERT INTO usage_records(source,confidence) VALUES ('companion','unknown')"),
        ("orphan", "INSERT INTO companion_notes(origin,body) VALUES ('cli','合成旧库人设')"),
        ("partitioned", "INSERT INTO memories(kind,content) VALUES ('user','合成旧库人设')"),
        ("rls", "ALTER TABLE life_threads ENABLE ROW LEVEL SECURITY"),
        ("unexpected", "CREATE TABLE unrelated(id int)"),
        ("other_schema", "CREATE SCHEMA extra; CREATE TABLE extra.life_threads(id int)"),
        ("missing", "DROP TABLE actor_expressions"),
    ):
        target = database(cluster, name, fresh.db)
        target.sql(statement)
        before = fingerprint(target)
        assert not restore(target) and before == fingerprint(target), name
    print("PASS 9 occupied or nonstandard targets rejected; table and sequence fingerprints unchanged")
    before = fingerprint(fresh)
    with busy(fresh):
        assert not restore(fresh) and before == fingerprint(fresh)
    fresh.sql(f"ALTER DATABASE {fresh.db} SET default_transaction_isolation='repeatable read'")
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        assert sum(ex.map(restore, [fresh] * 4)) == 1
    assert fresh.sql("SELECT count(*) FROM companion_imports") == "1"
    assert fresh.sql("SELECT status FROM companion_paths") == "paused"
    assert not restore(fresh)
    print("PASS busy target rejected before writing; four restores, one paused path, no replay")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    with isolated_pg(parser.parse_args().binary.resolve(strict=True)) as cluster:
        exercise(cluster)
