#!/usr/bin/env python3
"""Real desktop/desk over two fresh loopback-only PG clusters and a local recorder.

Use an unprivileged Unix account, stock PostgreSQL 17 and pgvector. The
synthetic app login gets no grants on system functions or monitoring roles.
"""
import argparse
import contextlib
import json
from pathlib import Path
import secrets
import uuid

from chat_reconnect import console, desktop, swap
from companion_studio_reconnect import recorder
from companion_watch_smoke import event, fingerprint, recovered_target, restart
from continuity_replay import Run, invoke
from isolated_pg import dsn, isolated_pg
from migration_lineage_smoke import database

READABLE = "SELECT has_function_privilege('pg_catalog.pg_control_system()','EXECUTE')"
IDENTITY = "SELECT system_identifier FROM pg_catalog.pg_control_system()"
WARNING = "无法读取 PostgreSQL 系统标识"
MESSAGE = "关于冬日画集，我决定选墨蓝。"
REPLY = "画集用墨蓝。"


def setup(cluster, password):
    db = database(cluster, "active")
    db.command("migrate")
    db.sql(f"""CREATE ROLE app LOGIN PASSWORD '{password}' NOSUPERUSER NOCREATEDB
        NOCREATEROLE NOINHERIT NOBYPASSRLS NOREPLICATION;
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO app;
        GRANT USAGE ON ALL SEQUENCES IN SCHEMA public TO app;
        REVOKE ALL ON _sqlx_migrations FROM app;
        GRANT SELECT(version,success,checksum) ON _sqlx_migrations TO app;""")
    env = dict(db.env, PGUSER="app", PGPASSWORD=password, RUST_LOG="warn",
               DATABASE_URL=dsn(db.env["PGPORT"], "app", password, db.db))
    app = Run(db.binary, env, db.tmp, db.db, None)
    assert app.sql("""SELECT current_user,rolsuper,rolcreatedb,rolcreaterole,rolreplication,rolbypassrls,
                      pg_has_role('pg_monitor','MEMBER'),has_table_privilege('_sqlx_migrations','SELECT')
                      FROM pg_roles WHERE rolname=current_user""") == "app|f|f|f|f|f|f|f"
    assert app.sql(READABLE) == "t", "expected stock pg_control_system() privileges"
    return db, app


def pg(cluster, *args):
    invoke(["pg_ctl", "-D", "cluster", "-w", "-l", str(Path(cluster.tmp) / "server.log"),
            *args], cluster.env, cluster.tmp)


@contextlib.contextmanager
def substitute(source, other, app):
    for c in (source, other):
        assert Path(c.sql("SHOW data_directory")).resolve() == (Path(c.tmp) / "cluster").resolve()
    pg(source, "-m", "fast", "stop")
    try:
        pg(other, "-m", "fast", "stop")
        try:
            pg(other, "-o", "-p " + source.env["PGPORT"], "start")
            try:
                expected = (Path(other.tmp) / "cluster").resolve()
                # The observer uses the second fixture's owner on the original
                # port; the resident clients keep their unmodified app DSN.
                env = dict(other.env, PGPORT=source.env["PGPORT"])
                env["DATABASE_URL"] = dsn(env["PGPORT"], env["PGUSER"], env["PGPASSWORD"], app.db)
                observer = Run(app.binary, env, other.tmp, app.db, None)
                assert Path(observer.sql("SHOW data_directory")).resolve() == expected
                yield observer
            finally:
                pg(other, "-m", "fast", "stop")
        finally:
            pg(other, "start")
    finally:
        pg(source, "start")


@contextlib.contextmanager
def held_chat(app):
    """Hold the reply after startup checks and reads, before the archive."""
    with recorder() as (server, received, release):
        server.reply = REPLY
        with desktop(app, server, MESSAGE, str(uuid.uuid4())) as pending:
            assert received.wait(5)

            def finish(*, warned):
                release.set()
                out, err = pending.communicate(timeout=6)
                assert pending.returncode == 0 and len(server.captured) == 1
                assert all(x not in out + err for x in (app.env["PGPASSWORD"], "postgresql://", MESSAGE))
                assert WARNING not in out and err.count(WARNING) == int(warned)
                frames = [json.loads(line) for line in out.splitlines()]
                terminal = [f["type"] for f in frames if f["type"] in ("done", "error")]
                assert terminal == [frames[-1]["type"]]
                if terminal == ["error"]:
                    assert "target_changed" in frames[-1]["message"]
                return terminal[0]

            yield finish


def restricted(source, other, original, app, replacement):
    # Change only a disposable database's ACL, not its OID or cluster identity.
    with held_chat(app) as finish:
        original.sql("REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM PUBLIC")
        assert app.sql(READABLE) == "f"
        rows = fingerprint(original, sequences=False)
        restart(source)
        before = recovered_target(original, rows)
        assert finish(warned=False) == "error"
        assert fingerprint(original) == before
    event("PASS readable to denied on the same database: stopped before archive")

    # Changing from None to a readable ID also invalidates the pin. The other
    # cluster has default permissions, so this test never needs a system grant.
    before = fingerprint(replacement)
    with held_chat(app) as finish, substitute(source, other, app) as observer:
        assert app.sql(READABLE) == "t"
        assert finish(warned=True) == "error"
        assert fingerprint(observer) == before
    event("PASS denied to readable at identical OIDs: one warning, stopped before archive")

    assert app.sql(READABLE) == "f"
    with held_chat(app) as finish:
        restart(source)
        assert finish(warned=True) == "done"
        assert original.sql("SELECT role,content FROM sessions ORDER BY id") == f"user|{MESSAGE}\nassistant|{REPLY}"
    event("PASS denied throughout: one warning, same database restart saved exactly one pair")

    clone = database(source, "clone", original.db)
    oid = "SELECT oid FROM pg_database WHERE datname=current_database()"
    assert clone.sql(oid) != original.sql(oid)
    with held_chat(app) as finish:
        before = swap(source, original, clone)
        assert app.sql(READABLE) == "f"
        assert finish(warned=True) == "error"
        assert fingerprint(original) == before
    event("PASS denied throughout: same-cluster template clone rejected, public rows and sequences unchanged")


def exercise(source, other):
    password = secrets.token_hex(32)
    original, app = setup(source, password)
    replacement, incoming = setup(other, password)
    keys = """SELECT d.oid,n.oid,'_sqlx_migrations'::regclass::oid,
              (SELECT md5(string_agg(version||':'||success||':'||encode(checksum,'hex'),',' ORDER BY version))
               FROM _sqlx_migrations)
              FROM pg_database d,pg_namespace n WHERE d.datname=current_database() AND n.nspname=current_schema()"""
    assert app.sql(keys) == incoming.sql(keys)
    assert app.sql(IDENTITY) != incoming.sql(IDENTITY)
    event("two initdb clusters, non-superuser, no pg_monitor, same DB/schema/ledger OIDs and "
          "checksums: " + app.sql(keys) + ", distinct readable system IDs")
    before = fingerprint(replacement)
    with console(app, "desk") as (_, send, read):
        restart(source)
        send("/记下 关于离线灯塔，我还要核对潮汐。")
        read("已记下原话")
        assert original.sql("SELECT origin,body FROM companion_notes") == "desk|关于离线灯塔，我还要核对潮汐。"
        event("same cluster restart preserved desk")
        with held_chat(app) as finish, substitute(source, other, app) as observer:
            assert fingerprint(observer) == before
            response = finish(warned=False)
            send("/记下 关于纸帆小队，我还要核对船票。")
            output = read("target_changed", "已记下原话")
            counts = observer.sql("SELECT (SELECT count(*) FROM sessions),(SELECT count(*) FROM companion_notes)")
            event(f'replacement: desktop={response}, desk_rejected={"target_changed" in output}, '
                  f'sessions|notes={counts}, requests=1')
            assert response == "error" and "target_changed" in output
            assert fingerprint(observer) == before
    assert fingerprint(replacement) == before
    event("PASS two-cluster substitution: no desktop archive or desk note on replacement")
    restricted(source, other, original, app, replacement)


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    binary = parser.parse_args().binary.resolve(strict=True)
    with isolated_pg(binary) as left, isolated_pg(binary) as right:
        exercise(left, right)


if __name__ == "__main__":
    main()
