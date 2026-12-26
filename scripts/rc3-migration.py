"""Exercise RC1, RC2 and context releases with real PostgreSQL, pg_dump and pg_restore.

Arguments: RC1_BINARY RC2_BINARY CONTEXT_BINARY CANDIDATE_BINARY RESULT_JSON [RC3_046_BINARY].
Requires HC_DISPOSABLE=yes and loopback PGHOST, PGPORT, PGUSER, PGPASSWORD.
Only databases created by fresh_database() are touched.
"""

from contextlib import ExitStack
from hashlib import sha256, sha384
from pathlib import Path
from urllib.parse import urlsplit
import json
import os
import subprocess as sp
import sys
import tempfile
import uuid

from psycopg import sql
from rc2_lab import fresh_database, save


def ledger(db):
    return db.execute(
        "SELECT version,description,success,installed_on,checksum,execution_time "
        "FROM _sqlx_migrations ORDER BY version"
    ).fetchall()


def seed(db, version):
    who = uuid.uuid4()
    source = db.execute(
        "INSERT INTO sessions(session_id,role,content) VALUES (%s,'user','周三再寄，不是周二') RETURNING id",
        (who,),
    ).fetchone()[0]
    scope = "conversation:feishu:" + str(who)
    db.execute("INSERT INTO memories(kind,scope,content) VALUES('user',%s,'只寄样本')", (scope,))
    db.execute(
        "INSERT INTO conversation_state(session_id,channel,revision) VALUES(%s,'feishu',7)", (who,)
    )
    db.execute(
        "INSERT INTO life_reminders(content,due_at,status,repeat_rule) VALUES('带样本',now(),'review','weekly:3')"
    )
    db.execute(
        "INSERT INTO feishu_inbox(app_id,message_id,outcome) VALUES ('fixture','m1','processing')"
    )
    db.execute("INSERT INTO companion_consent(session_id,enabled) VALUES(%s,false)", (who,))
    if version == 36 or version>=42:
        db.execute("INSERT INTO companion_peers VALUES(%s,'app','sender',true,'chat')", (who,))
        watch = db.execute(
            "INSERT INTO companion_watches(session_id,subject,predicate,topic,unit,min_change) "
            "VALUES(%s,'book','ping','排版延迟','ms',40) RETURNING id",
            (who,),
        ).fetchone()[0]
        db.execute(
            "INSERT INTO companion_threads(watch_id,source_id,baseline,status) VALUES(%s,%s,10,'withdrawn')",
            (watch, source),
        )
        db.execute("UPDATE conversation_epochs SET epoch=3 WHERE scope=%s", (scope,))
    if version == 39 or version>=42:
        db.execute(
            "INSERT INTO context_links(code,owner,owner_channel,peer,peer_channel,kind,accepted) "
            "VALUES(gen_random_uuid(),%s,'feishu',gen_random_uuid(),'tg','原话',true)",
            (who,),
        )
        db.execute(
            "INSERT INTO context_images(session_id,source_id,note,expires_at) VALUES(%s,%s,'蓝册',now()+interval '1 day')",
            (who, source),
        )
        db.execute(
            "INSERT INTO context_edges(session_id,source_id,subject,predicate,object,state,observed) "
            "VALUES(%s,%s,'快递','寄出','周三','变更',now())",
            (who, source),
        )


def snapshot(db, version):
    tables = [
        "sessions",
        "memories",
        "conversation_state",
        "life_reminders",
        "feishu_inbox",
        "companion_consent",
    ]
    if version == 36 or version >= 42:
        tables.extend(
            ["companion_peers", "companion_watches", "companion_threads", "conversation_epochs"]
        )
    if version >= 39:
        tables.extend(["context_links", "context_images", "context_edges", "context_versions"])
    if version >= 42:
        tables.append("qq_message_sources")
    if version >= 43:
        tables.append("action_receipts")
    result = {}
    for table in tables:
        expr = "to_jsonb(t)"
        if table == "feishu_inbox" and version in (34, 39):
            expr += "-'session_id'"
        # New fields have no predecessor. Project away only their NULLs;
        # any non-NULL backfill will still fail the intact-row comparison.
        added={"sessions":"source_epoch","companion_consent":"paused_until","conversation_state":"reminder_key"}.get(table)
        if added and version<47:
            expr=f"CASE WHEN to_jsonb(t)->>'{added}' IS NULL THEN to_jsonb(t)-'{added}' ELSE to_jsonb(t) END"
        stmt = sql.SQL(f"SELECT ({expr})::text FROM {{}} t ORDER BY 1").format(
            sql.Identifier(table)
        )
        result[table] = db.execute(stmt).fetchall()
    return result


def run(rc1, rc2, context, candidate, dst, rc3=None):
    if any(os.environ.get(k) for k in ("PGHOSTADDR", "PGSERVICE", "PGSERVICEFILE")):
        raise RuntimeError("disable alternate PostgreSQL routes in this isolated test")
    binaries = [Path(x).resolve(strict=True) for x in (rc1, rc2, context, rc3, candidate) if x]
    candidate = binaries[-1]
    report = dict(binary_sha256=[sha256(x.read_bytes()).hexdigest() for x in binaries], checks={})

    def check(label, result):
        report["checks"][label] = bool(result)
        save(dst, report)
        print(label, bool(result), flush=True)
        if not result:
            raise AssertionError(label)

    with tempfile.TemporaryDirectory() as td, ExitStack() as stack:

        def fresh():
            return stack.enter_context(fresh_database())

        def preflight(url, version):
            inspect = Path(__file__).resolve().with_name("rc3-migration-inspect.py")
            r = sp.run(
                [sys.executable, inspect],
                cwd=td,
                env=dict(os.environ, DATABASE_URL=url),
                capture_output=True,
                timeout=30,
                check=True,
            )
            info = json.loads(r.stdout)
            check(f"v{version}_preflight", info["compatible"] and info["version"] == version)

        def command(url, *args):
            env = {
                k: v
                for k, v in os.environ.items()
                if k.upper()
                in {
                    "PATH",
                    "SYSTEMROOT",
                    "TEMP",
                    "TMP",
                    "WINDIR",
                    "COMSPEC",
                    "SYSTEMDRIVE",
                    "PGHOST",
                    "PGUSER",
                    "PGPASSWORD",
                    "PGPORT",
                    "PGCLIENTENCODING",
                }
            }
            env.update(DATABASE_URL=url, HOME=td, USERPROFILE=td)
            sp.run(
                args,
                env=env,
                cwd=td,
                check=True,
                timeout=180,
                stdin=sp.DEVNULL,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
            )

        def dump(url, name):
            command(url, "pg_dump", "-Fc", "-f", name, urlsplit(url).path[1:])

        def restore(name):
            c, u = fresh()
            command(
                u,
                "pg_restore",
                "--single-transaction",
                "--exit-on-error",
                "-d",
                urlsplit(u).path[1:],
                name,
            )
            return c, u

        db, url = fresh()
        command(url, candidate, "migrate")
        canonical = ledger(db)
        top = len(canonical)
        report.update(
            postgres=db.info.server_version,
            latest=top,
            pgvector=db.execute(
                "SELECT extversion FROM pg_extension WHERE extname='vector'"
            ).fetchone()[0],
        )
        preflight(url, top)
        check(
            "fresh",
            top >= 44
            and all(v == i and success for i, (v, _, success, *_) in enumerate(canonical, 1)),
        )
        migrations = Path(__file__).resolve().parents[1] / "crates" / "yq-db" / "migrations"
        files = sorted(migrations.glob("*.sql"))
        check(
            "source_bytes",
            len(files) == top
            and all(row[4] == sha384(f.read_bytes()).digest() for row, f in zip(canonical, files)),
        )
        for old, version in zip(binaries[:-1], (34, 36, 39, 46)):
            tag = f"v{version}_"
            db, url = fresh()
            command(url, old, "migrate")
            preflight(url, version)
            original = ledger(db)
            check(tag + "baseline", len(original) == version)
            seed(db, version)
            before = snapshot(db, version)
            dump(url, "before.dump")
            command(url, candidate, "migrate")
            upgraded = ledger(db)
            check(
                tag + "intact", upgraded[:version] == original and snapshot(db, version) == before
            )
            check(
                tag + "converged",
                sorted((r[1], r[4]) for r in upgraded) == sorted((r[1], r[4]) for r in canonical),
            )
            after = snapshot(db, top)
            command(url, candidate, "migrate")
            check(tag + "idempotent", ledger(db) == upgraded and snapshot(db, top) == after)
            dump(url, "after.dump")
            rebuilt, rebuilt_url = restore("after.dump")
            command(rebuilt_url, candidate, "migrate")
            check(tag + "restore", ledger(rebuilt) == upgraded and snapshot(rebuilt, top) == after)
            prior, prior_url = restore("before.dump")
            command(prior_url, old, "migrate")
            check(
                tag + "rollback", ledger(prior) == original and snapshot(prior, version) == before
            )
            check(tag + "new_db_intact", ledger(db) == upgraded and snapshot(db, top) == after)


if __name__ == "__main__":
    run(*sys.argv[1:])
