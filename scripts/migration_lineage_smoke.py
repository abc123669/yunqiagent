#!/usr/bin/env python3
"""Check migration preflight and startup guards on a disposable cluster only.

No DSN parameter. The shared prefix is built from the exact SQL bytes in this
checkout. The divergent main ledger is synthetic; this is not a data converter.
"""
import argparse
import hashlib
import json
from pathlib import Path
import secrets
import subprocess

from continuity_replay import Run
from isolated_pg import dsn, isolated_pg


SOURCES = Path(__file__).resolve().parents[1] / "crates/yq-db/migrations"
# Git blob at 982aa4f, 029_life_reminder_repeat.sql. Never substitute this
# value for a recorded checksum in a real database.
REPEAT_HASH = "242edd8df684b40b0aa9f9831cea4ddeb582391aa05bd77a3aded89755d8bd0d41bb762593d7d30a3603b6f7445f3f67"
LEDGER = """CREATE TABLE _sqlx_migrations (
    version bigint PRIMARY KEY, description text NOT NULL,
    installed_on timestamptz NOT NULL DEFAULT now(), success boolean NOT NULL,
    checksum bytea NOT NULL, execution_time bigint NOT NULL)"""


def database(cluster, name, template="template0"):
    cluster.sql(f"CREATE DATABASE {name} TEMPLATE {template}")
    e = cluster.env
    url = dsn(e["PGPORT"], e["PGUSER"], e["PGPASSWORD"], name)
    return Run(cluster.binary, dict(e, DATABASE_URL=url), cluster.tmp, name, None)


def check(r, state, url=None):
    p = subprocess.run([r.binary, "migrate", "--check", "--json"],
                       env=dict(r.env, DATABASE_URL=url or r.env["DATABASE_URL"]),
                       cwd=r.tmp, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                       text=True, timeout=30)
    report = json.loads(p.stdout)
    assert p.returncode == (0 if state in ("empty", "shared_pre_029", "companion_3") else 1), report
    assert report["state"] == state and report["read_only"], report
    assert report["compatible"] == (p.returncode == 0)
    assert all(k not in p.stdout + p.stderr for k in
               (r.env["PGPASSWORD"], "postgresql://", "合成提醒正文"))
    return report


def history(r):
    return r.sql("""SELECT md5(jsonb_agg(t ORDER BY version)::text) FROM _sqlx_migrations t;
        SELECT md5(jsonb_agg(t ORDER BY id)::text) FROM life_reminders t;
        SELECT md5(string_agg(relname,',' ORDER BY relname))
        FROM pg_class WHERE relnamespace='public'::regnamespace""")


def expect_block(r, *args):
    try:
        r.command(*args)
    except RuntimeError as err:
        assert "预检已阻止写入" in str(err), str(err)[:180]
        return
    raise AssertionError("Expected an incompatible migration to be rejected")


def prefix(r):
    r.sql(LEDGER)
    for path in sorted(SOURCES.glob("*.sql")):
        version = int(path.name.split("_")[0])
        if version > 28:
            continue
        body = path.read_bytes()
        digest = hashlib.sha384(body).hexdigest()
        r.sql("BEGIN;\n" + body.decode() + f"""
            INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
            VALUES ({version},'fixture',TRUE,decode('{digest}','hex'),0); COMMIT;""")
    r.sql("""INSERT INTO life_reminders(content,due_at)
             VALUES('合成提醒正文',now()+interval '2 days')""")


def exercise(cluster):
    new = database(cluster, "new_db")
    assert check(new, "empty")["next"] == 1
    assert not new.sql("SELECT to_regclass('_sqlx_migrations')")
    new.command("migrate")
    current = check(new, "companion_3")
    assert current["next"] is None and current["verified_through"] == current["target"]
    before = history(new)
    # The audit role cannot read application rows or create a ledger.
    token = secrets.token_hex(32)
    new.sql(f"CREATE ROLE auditor LOGIN NOINHERIT PASSWORD '{token}'")
    audit_url = dsn(new.env["PGPORT"], "auditor", token, new.db)
    check(new, "unavailable", audit_url)
    new.sql("""GRANT USAGE ON SCHEMA public TO auditor;
        ALTER ROLE auditor SET default_transaction_read_only=on;
        GRANT SELECT(version,success,checksum) ON _sqlx_migrations TO auditor""")
    assert check(new, "companion_3", audit_url) == current
    assert history(new) == before
    print("PASS empty database stays empty, current branch, read-only ledger-only auditor, denied access is unknown")

    shared = database(cluster, "shared_db")
    prefix(shared)
    before = history(shared)
    assert check(shared, "shared_pre_029")["next"] == 29 and before == history(shared)
    other = database(cluster, "main_158", shared.db)
    other.sql(f"""ALTER TABLE life_reminders ADD COLUMN repeat_rule text;
        INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
        VALUES (29,'life reminder repeat',TRUE,decode('{REPEAT_HASH}','hex'),0);
        INSERT INTO life_reminders(content,due_at,repeat_rule)
        VALUES('合成提醒正文',now()+interval '3 days','weekdays')""")
    fingerprint = history(other)
    wrong = check(other, "main_repeat_029")
    assert wrong["verified_through"] == 28 and wrong["conflict_at"] == 29
    assert wrong["next"] is None
    expect_block(other, "migrate")
    expect_block(other, "companion", "home")
    desktop = json.loads(other.command("desktop-stdio", data='{"kind":"today"}\n'))
    assert desktop["type"] == "error" and "main_repeat_029" in desktop["message"]
    assert history(other) == fingerprint and not other.sql("SELECT to_regclass('companion_events')")
    shared.command("migrate")
    shared.command("migrate")
    assert check(shared, "companion_3") == current
    assert shared.sql("SELECT count(*) FROM life_reminders WHERE content='合成提醒正文'") == "1"
    assert history(other) == fingerprint
    print("PASS real 001–028 prefix upgrades separately; synthetic #158 conflict blocked on explicit and implicit migration; original rows unchanged")

    for database_name, version, success, digest, state in [
        ("unrelated_029", 29, True, "ab"*48, "unknown_029"),
        ("failed_029", 29, False, "ab"*48, "failed_migration"),
        ("missing_029", 30, True, "ab"*48, "version_gap"),
        ("newer_schema", 9999, True, "ab"*48, "unknown_version"),
    ]:
        # Malformed rows only in separate synthetic databases, never repair or
        # change a checksum in a ledger produced by the migrator.
        case = database(cluster, database_name)
        case.sql(LEDGER)
        for path in sorted(SOURCES.glob("*.sql")):
            v = int(path.name.split("_")[0])
            if v <= 28:
                h = hashlib.sha384(path.read_bytes()).hexdigest()
                case.sql(f"INSERT INTO _sqlx_migrations VALUES ({v},'test',now(),true,decode('{h}','hex'),0)")
        case.sql(f"""INSERT INTO _sqlx_migrations VALUES
            ({version},'companion threads',now(),{success},decode('{digest}','hex'),0)""")
        assert check(case, state)["next"] is None
        expect_block(case, "migrate")
        assert not case.sql("SELECT to_regclass('sessions')")
    empty = database(cluster, "no_ledger")
    empty.sql("CREATE TABLE sessions(id bigint)")
    check(empty, "untracked_schema")
    expect_block(empty,"migrate")
    assert not empty.sql("SELECT to_regclass('_sqlx_migrations')")
    split = database(cluster, "different_path", new.db)
    split.sql(f"CREATE SCHEMA other; ALTER DATABASE {split.db} SET search_path=other,public")
    check(split, "schema_ambiguous")
    mixed = database(cluster, "mixed_schema", new.db)
    mixed.sql("ALTER TABLE life_reminders ADD COLUMN repeat_rule text")
    check(mixed, "schema_conflict")
    expect_block(mixed, "migrate")
    fake = database(cluster, "wrong_kind")
    fake.sql("CREATE VIEW _sqlx_migrations AS SELECT 1 AS version")
    check(fake, "schema_ambiguous")
    print("PASS unknown 029, interrupted migration, version gap, newer database, untracked tables, mixed markers and mismatched schema")


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    with isolated_pg(parser.parse_args().binary.resolve(strict=True)) as cluster:
        exercise(cluster)


if __name__ == "__main__":
    main()
