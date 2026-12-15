#!/usr/bin/env python3
"""Check migration preflight and startup guards on a disposable cluster only.

No DSN parameter. The shared prefix is built from the exact SQL bytes in this
checkout. The main ledger is synthetic; --main-158-sql additionally verifies
the upstream DDL byte for byte, applies it, and restores both databases.
"""
import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import subprocess
import threading
import uuid

from continuity_replay import Capture, Run, invoke
from isolated_pg import dsn, fingerprint as contents, isolated_pg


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


def prefix(r, through=28):
    r.sql(LEDGER)
    for path in sorted(SOURCES.glob("*.sql")):
        version = int(path.name.split("_")[0])
        if version > through:
            continue
        body = path.read_bytes()
        digest = hashlib.sha384(body).hexdigest()
        r.sql("BEGIN;\n" + body.decode() + f"""
            INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
            VALUES ({version},'fixture',TRUE,decode('{digest}','hex'),0); COMMIT;""")
    r.sql("""INSERT INTO life_reminders(content,due_at)
             VALUES('合成提醒正文',now()+interval '2 days')""")


def pending(r, next_version):
    # No terminal, model or real owner is required, including on error paths.
    # Run with a writable login so an accidental migrator actually succeeds.
    before = contents(r)
    for args in ((), ("desk",), ("home",), ("today",), ("show", "1"), ("inbox",),
                 ("note",), ("start", "试用", "试读"), ("watch",), ("studio", "tick"),
                 ("studio", "prepare", "1", "--confirm", "preview")):
        p = subprocess.run([r.binary, "companion", *args], input="试用手记\n",
                           env=r.env, cwd=r.tmp, text=True, capture_output=True, timeout=8)
        assert p.returncode == 1, (r.db, args, p.returncode)
        for hint in ("pending_migration", f"{next_version:03}", "migrate --check", "yunqiagent migrate。"):
            assert hint in p.stderr, (r.db, args, hint)
        assert all(x not in p.stdout + p.stderr for x in
                   (r.env["PGPASSWORD"], "postgresql://", "试用手记", "合成提醒正文"))
    assert contents(r) == before, r.db


def reject_startup(r, pending_version, prompt):
    before = contents(r)
    reason = (f"pending_migration：尚待迁移 {pending_version:03}"
              if pending_version else "main_repeat_029")
    private = (r.env["PGPASSWORD"], "postgresql://", prompt, "合成提醒正文")
    for args in (("repl",), ("repl", "--continue"), ("tui",), ("continuity", "open"),
                 ("life", "remind", "list"), ("life", "remind", "flush"), ("hub", "tasks"),
                 ("mem", "list"), ("state", "goals"), ("usage", "today")):
        data = prompt + "\n\nquit\n" if "--continue" in args else "quit\n"
        p = subprocess.run([r.binary, *args], input=data, capture_output=True,
                           text=True, env=r.env, cwd=r.tmp, timeout=8)
        assert p.returncode == 1 and reason in p.stderr, (r.db, args)
        assert not p.stdout and not any(x in p.stderr for x in private), (r.db, args)
    for kind in ("info", "today", "home", "memories", "inbox", "pickup", "local", "chat"):
        req = dict(kind="chat" if kind == "local" else kind,
                   input="/我们" if kind == "local" else prompt, session=str(uuid.uuid4()))
        # A successful SSH exec is not a successful chat: exactly one error
        # frame and no earlier deltas or capability claims.
        text = r.command("desktop-stdio", data=json.dumps(req) + "\n")
        frame = json.loads(text)
        assert frame["type"] == "error" and reason in frame["message"], (r.db, kind)
        assert not any(x in text for x in private), (r.db, kind)
    # The offline inbox remains available but must not claim pending deliveries.
    assert "没有未读通知" in r.command("notices")
    assert not list((Path(r.tmp) / ".yunqiagent/notices").glob("reminders-*.md"))
    assert contents(r) == before and not r.server.captured, r.db


def application_startup(cluster, shared, previous, other):
    """A writable login and a working model recorder catch silent fallbacks."""
    prompt = "关于试用画册，我决定用天蓝色。"
    with ThreadingHTTPServer(("127.0.0.1", 0), Capture) as recorder:
        recorder.captured = []
        threading.Thread(target=recorder.serve_forever, daemon=True).start()
        try:
            upgrade = database(cluster, "startup_previous", previous.db)
            for r, pending_version in (
                (database(cluster, "startup_empty"), 1),
                (database(cluster, "startup_old", shared.db), 29),
                (database(cluster, "startup_main", other.db), None),
                (upgrade, 44),
            ):
                r.server = recorder
                r.env.update(YQ_LLM_API_KEY="synthetic-fixture", YQ_LLM_TIMEOUT_SECS="2",
                             YQ_LLM_BASE_URL=f"http://127.0.0.1:{recorder.server_port}/v1",
                             YQ_LLM_MODEL="recorder")
                if pending_version != 1:
                    r.sql("UPDATE life_reminders SET due_at=now()-interval '1 minute'")
                reject_startup(r, pending_version, prompt)
            print("PASS 18 startup refusals + offline notices per empty/028/main-029/043: "
                  "no requests, delivery, desktop deltas or public data/sequence changes")

            # Upgrade the 043 clone explicitly. A broken HTTP recorder or
            # disabled reminder dispatch must not count as safe rejection.
            upgrade.command("migrate")
            assert check(upgrade, "companion_3")["next"] is None
            assert json.loads(upgrade.command("desktop-stdio", data='{"kind":"info"}\n'))["type"] == "info"
            assert upgrade.command("repl", data="quit\n").count("合成提醒正文") == 1
            assert "合成提醒正文" not in upgrade.command("repl", data="quit\n")
            assert upgrade.sql("SELECT status,local_state FROM life_reminders") == "delivered|delivered"
            upgrade.chat(prompt)
            upgrade.chat("试用画册用什么颜色？", "repl")
            assert len(recorder.captured) == 2
            assert upgrade.sql("""SELECT companion_origin,count(*) FROM sessions WHERE role='user'
                                  GROUP BY 1 ORDER BY 1""") == "desktop|1\nrepl|1"
            assert upgrade.sql("SELECT count(*) FROM sessions") == "4"
            print("PASS explicit 043 upgrade: info works, one local delivery, "
                  "two loopback requests and two attributable chat turns")
        finally:
            recorder.shutdown()


def restore_copy(cluster, original):
    """Always restore into a separately created empty database; never overlay."""
    archive = str(Path(cluster.tmp) / f"{original.db}.dump")
    invoke(["pg_dump", "--format=custom", "--file", archive, original.db],
           original.env, original.tmp)
    copy = database(cluster, original.db + "_restore")
    invoke(["pg_restore", "--exit-on-error", "--single-transaction",
            "--dbname", copy.db, archive], copy.env, copy.tmp)
    assert history(original) == history(copy)
    return copy


def check_main(other):
    fingerprint = history(other)
    wrong = check(other, "main_repeat_029")
    assert wrong["verified_through"] == 28 and wrong["conflict_at"] == 29
    assert wrong["next"] is None
    expect_block(other, "migrate")
    expect_block(other, "companion", "home")
    expect_block(other, "companion", "return")
    expect_block(other, "companion", "studio", "tick")
    expect_block(other, "life", "remind", "list")
    desktop = json.loads(other.command("desktop-stdio", data='{"kind":"today"}\n'))
    assert desktop["type"] == "error" and "main_repeat_029" in desktop["message"]
    assert history(other) == fingerprint and not other.sql("SELECT to_regclass('companion_events')")


def check_false_matches(cluster, other):
    # Keep the known 029 row byte-for-byte. The *rest* must match as well.
    # Change disposable clones only, never the original or a migration file.
    for name, sql, state, version in (
        ("altered_prefix", "UPDATE _sqlx_migrations SET checksum='changed'::bytea WHERE version=12",
         "checksum_mismatch", 12),
        ("incomplete_prefix", "DELETE FROM _sqlx_migrations WHERE version=7", "version_gap", 7),
        ("later_main", """INSERT INTO _sqlx_migrations VALUES
             (30,'unknown',now(),true,decode(repeat('ab',48),'hex'),0)""", "unknown_version", 30),
        ("missing_rule", "ALTER TABLE life_reminders DROP COLUMN repeat_rule", "schema_conflict", 29),
    ):
        copy = database(cluster, name, other.db)
        copy.sql(sql)
        before = history(copy)
        assert check(copy, state)["conflict_at"] == version
        expect_block(copy, "migrate")
        assert history(copy) == before
    print("PASS an exact #158 checksum cannot mask prior damage, a future migration or a missing repeat column")


def restore_both(cluster, other, shared):
    def records(r):
        items = json.loads(r.command("companion", "--json", "checkin", "list", "--all"))
        scene = json.loads(r.command("companion", "--json", "pickup"))
        assert len(items) == 1 and items[0]["source"]["origin"] == "手记/cli"
        assert "检查木桨" in items[0]["source"]["quote"]
        assert scene["step_title"] == "先选底图" and not scene["changed"]
        return items, scene

    # Reminder values and constraints have to survive the main round trip.
    old = history(other)
    main_copy = restore_copy(cluster, other)
    for r in (other, main_copy):
        assert r.sql("""SELECT count(*) FROM pg_constraint
            WHERE conrelid='life_reminders'::regclass
              AND conname='life_reminders_repeat_rule_check'""") == "1"
        assert r.sql("""SELECT coalesce(repeat_rule,'once'),count(*) FROM life_reminders
                        GROUP BY 1 ORDER BY 1""") == "daily|1\nonce|1\nweekdays|1"
    check_main(main_copy)
    assert history(main_copy) == old

    # The other branch has separate owner-authored notes and a live handoff.
    note = json.loads(shared.command("companion", "--json", "note",
                                     data="关于蓝色船票，我还要检查木桨。\n"))
    shared.command("companion", "checkin", "plan", str(note["turn_no"]), "1d")
    item = json.loads(shared.command("companion", "--json", "start", "晨雾相册", "选一页照片"))
    shared.command("companion", "add", str(item["id"]), "先选底图")
    shared.command("companion", "handoff", str(item["id"]))
    expected = records(shared)
    v3_copy = restore_copy(cluster, shared)
    assert check(v3_copy, "companion_3")["next"] is None
    v3_copy.command("migrate")
    assert records(v3_copy) == expected and history(shared) == history(v3_copy)
    assert history(other) == old
    print("PASS pinned main #158 SQL + pg_dump/pg_restore into two separate databases; main still blocked, 3.0 continuity preserved")


def exercise(cluster, main_sql):
    new = database(cluster, "new_db")
    assert check(new, "empty")["next"] == 1
    pending(new, 1)
    assert not new.sql("SELECT to_regclass('_sqlx_migrations')")
    new.command("migrate")
    current = check(new, "companion_3")
    assert current["next"] is None and current["verified_through"] == current["target"]
    before = history(new)
    readonly = database(cluster, "readonly_db", new.db)
    readonly.sql("ALTER DATABASE readonly_db SET default_transaction_read_only=on")
    assert readonly.sql("SHOW transaction_read_only") == "on"
    assert json.loads(readonly.command("companion", "--json", "home"))
    assert json.loads(readonly.command("continuity", "open")) == []
    assert json.loads(readonly.command("life", "remind", "list")) == []
    assert json.loads(readonly.command("hub", "tasks", "--json")) == []
    assert history(readonly) == before and contents(readonly) == contents(new)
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
    pending(shared, 29)
    assert history(shared) == before
    previous = database(cluster, "previous")
    prefix(previous, through=43)
    assert check(previous, "companion_3")["next"] == 44
    old = contents(previous)
    pending(previous, 44)
    assert "current" in json.loads(previous.command("companion", "--json", "return"))
    assert contents(previous) == old
    print("PASS 11 notebook commands each on empty/028/043; 043 return and current read-only home; "
          "all public table and sequence fingerprints unchanged")
    other = database(cluster, "main_158", shared.db)
    ddl = main_sql or "ALTER TABLE life_reminders ADD COLUMN repeat_rule text;"
    other.sql("BEGIN;\n" + ddl + f"""
        INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
        VALUES (29,'life reminder repeat',TRUE,decode('{REPEAT_HASH}','hex'),0);
        INSERT INTO life_reminders(content,due_at,repeat_rule)
        VALUES('合成提醒正文',now()+interval '3 days','weekdays'),
              ('合成日提醒',now()+interval '3 days','daily'); COMMIT;""")
    fingerprint = history(other)
    check_main(other)
    check_false_matches(cluster, other)
    application_startup(cluster, shared, previous, other)
    shared.command("migrate")
    shared.command("migrate")
    assert check(shared, "companion_3") == current
    assert shared.sql("SELECT count(*) FROM life_reminders WHERE content='合成提醒正文'") == "1"
    assert history(other) == fingerprint
    print("PASS real 001–028 prefix upgrades separately; #158 ledger blocked on explicit migration and normal startup; original rows unchanged")
    if main_sql:
        restore_both(cluster, other, shared)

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
    parser.add_argument("--main-158-sql", type=Path, help="exact 982aa4f Git blob; enables independent archive restores")
    args = parser.parse_args()
    main_sql = None
    if args.main_158_sql:
        source = args.main_158_sql.read_bytes()
        if hashlib.sha384(source).hexdigest() != REPEAT_HASH:
            parser.error("not the pinned #158 SQL bytes; no server started or SQL applied")
        main_sql = source.decode("utf-8")
    with isolated_pg(args.binary.resolve(strict=True)) as cluster:
        exercise(cluster, main_sql)


if __name__ == "__main__":
    main()
