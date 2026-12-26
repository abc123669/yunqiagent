"""Build both real SQL histories on a disposable PG cluster and exercise rc4_legacy.py.

Uses synthetic content only. Requires Git blobs for both historical commits.
"""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import time
import uuid

import psycopg
from psycopg.conninfo import make_conninfo
from psycopg.types.json import Jsonb

import rc4_legacy as legacy
from rc4_legacy_schema import PINS, blobs

SUMMARY = {}
A = "feat/v3.0"
B = "yunqiagent-3.0"


def check(case, condition):
    if not condition:
        raise RuntimeError(case)
    SUMMARY["checks"].append(case)


def scalar(db, sql, args=()):
    return db.execute(sql, args).fetchone()[0]


def baseline(db, lineage):
    # SQLx-compatible ledger for a newly created fixture only. Never executed by the migration tool.
    db.execute("""CREATE TABLE _sqlx_migrations(version bigint PRIMARY KEY, description text NOT NULL,
        installed_on timestamptz NOT NULL DEFAULT now(),success boolean NOT NULL,
        checksum bytea NOT NULL,execution_time bigint NOT NULL)""")
    for version, description, raw in blobs(PINS[lineage]):
        with db.transaction():
            db.execute(raw.decode("utf8"), prepare=False)
            db.execute("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) "
                       "VALUES(%s,%s,true,%s,0)", (version, description, hashlib.sha384(raw).digest()))


def seed(db, lineage, folder):
    ids = [uuid.uuid4() for _ in range(4)]
    profiles = []
    partners = [("onebot", "private:10001"), ("qqofficial", "qqc2c:Peer_B"), ("desktop", f"desktop:{ids[2]}")]
    with db.transaction():
        for index, (channel, label) in enumerate(partners):
            sid = ids[index]
            scope = "conversation:" + label
            first = 100 * index + 1
            profiles.append(dict(channel=channel, source_session=str(sid), key=label, owner_verified=True,
                                 allow_unmarked=lineage == A, history_ranges=[[first, first + 6], [first + 8, first + 10]],
                                 scopes=[scope], exclude=["被撤回"] if lineage == A else [],
                                 revisions=True, anchors=True, reminders=True))
            if channel in legacy.MAP_FILES:
                (folder / legacy.MAP_FILES[channel]).write_text(json.dumps({label: str(sid),
                    ("group:122" if index == 0 else "qqgroup:else"): str(ids[3])}), encoding="utf8")
            stamp = "2024-02-28 23:11:12.123456+08"
            events = [
                ("user", "原始收据是 7306 份，不含附件。"),
                ("assistant", "已记住。等你确认后我就改。"),
                ("tool", "tool-only"),
                ("user", "旧地点已过期"),
                ("assistant", "不能保留的转述"),
                ("user", "被撤回"),
                ("user", "蒙尘秘密"),
                ("user", "unknown owner"),
                ("user", "第二段对话：" + str(index)),
                ("user", "旧外部导入片段"),
                ("pending", "pending draft"),
                ("user", "长文本" * 3000 + "保留有效尾注"),
                ("assistant", "禁止传播旧图注"),
                ("assistant", "图注的另外一种说法"),
                ("user", "旧派生行"),
                ("assistant", "旧依赖的下游"),
                ("user", "已修改的来源"),
            ]
            profiles[-1]["history_ranges"][1][1] = first + 16
            if index == 0:
                profiles[-1]["history_ranges"].extend([[101, 105], [80000, 90000]])
            for offset, (role, body) in enumerate(events):
                db.execute("""INSERT INTO sessions(id,session_id,role,content,tool_calls,created_at)
                           VALUES(%s,%s,%s,%s,'{"tool_trace":"stale","offer":true}',%s)""",
                           (first + offset, sid, role, body, stamp))
                if lineage == B and role == "user" and offset != 7:
                    db.execute("UPDATE sessions SET companion_origin=%s WHERE id=%s",
                               (legacy.ORIGINS[channel], first + offset))
            db.execute("UPDATE sessions SET tool_calls=%s WHERE id=%s",
                       (Jsonb({"caption":"长图注" * 4000 + "被撤回"}), first + 12))
            db.execute("UPDATE sessions SET tool_calls=%s WHERE id=%s",
                       (Jsonb({"memory_ids":[first + 2]}), first + 14))
            if lineage == B:
                turn_no = first + 6
                db.execute("""INSERT INTO companion_events(turn_no,noticed_at,origin,source_id,char_start,char_count,
                    source_hash,topic,facet,lane,state,terms)
                    SELECT id,created_at,companion_origin,id,1,char_length(content),
                    md5(session_id::text||':'||content),'','','episode','recalled','{}'
                    FROM sessions WHERE id=%s""", (turn_no,))
                db.execute("INSERT INTO companion_veiled(turn_no) VALUES(%s)", (turn_no,))
                db.execute("""INSERT INTO companion_events(turn_no,noticed_at,origin,source_id,char_start,char_count,
                    source_hash,topic,facet,lane,state,terms)
                    SELECT id,created_at,companion_origin,id,1,char_length(content),
                    'stale-hash','','','episode','recalled','{}' FROM sessions WHERE id=%s""", (first + 16,))
                external = uuid.uuid4()
                db.execute("INSERT INTO companion_imports(id,digest,format,recorded_at) VALUES(%s,%s,'fixture',now())",
                           (external, secrets.token_hex(32)))
                db.execute("UPDATE sessions SET companion_import=%s WHERE id=%s", (external, first + 9))
            else:
                profiles[-1]["exclude"].extend(["蒙尘秘密", "旧外部导入片段","已修改的来源"])
            db.execute("""INSERT INTO memories(id,kind,scope,content,importance,created_at,updated_at,meta)
                    VALUES(%s,'user',%s,'旧版修订',0.88,%s,%s,'{"source":"user","verification":"confirmed"}')""",
                       (first, scope, stamp, stamp))
            db.execute("""UPDATE memories SET content=%s,updated_at='2024-05-12 10:50:00+08' WHERE id=%s""",
                       ("当前事实 " + str(index), first))
            db.execute("UPDATE memories SET embedding=array_fill(0.125::real, ARRAY[1024])::vector,"
                       "embedding_model='fixture' WHERE id=%s", (first,))
            db.execute("""INSERT INTO memories(id,scope,kind,content,expires_at,meta)
                VALUES(%s,%s,'user','旧地点已过期',now()-interval '1 day','{}'),
                      (%s,%s,'user','旧冲突事实',NULL,'{"lifecycle":"superseded"}'),
                      (%s,%s,'session_summary','旧压缩结论',NULL,'{}'),
                      (%s,%s,'user','蒙尘秘密',NULL,'{}'),
                      (%s,%s,'user','被 撤 回',NULL,'{}')""",
                      (first+1, scope, first+2, scope, first+3, scope, first+4, scope, first+5, scope))
            db.execute("UPDATE memories SET meta=meta||%s WHERE id=%s",
                       (Jsonb({"source_ids":[first]}), first))
            for n, refs in enumerate([{"source_ids":[first + 4]}, {"source_ids":[first + 12]},
                                      {"source_ids":[80001]}, {"memory_ids":[first + 7]},
                                      {"source_ids":[first + 15]}, {"source_ids":[first + 16]},
                                      {"source_ids":[101 if index == 0 else 1]}], 6):
                db.execute("INSERT INTO memories(id,scope,kind,content,meta) VALUES(%s,%s,'user','错误引用',%s)",
                           (first + n, scope, Jsonb(refs)))
            db.execute("""INSERT INTO memory_conflicts(old_memory_id,new_content,reason,status)
                       VALUES(%s,'另一个候选','test','rejected'),(%s,'未批准','test','pending')""", (first, first))
            db.execute("""INSERT INTO memory_anchors(scope,entity,summary,anchor_kind) VALUES(%s,'蓝册','仅供本人','relationship')""",
                       (label,))
            for state in ("pending", "cancelled", "delivered"):
                db.execute("INSERT INTO life_reminders(session_key,channel,content,due_at,status) "
                           "VALUES(%s,'qq','邮件清单',now()-interval '5 minutes',%s)", (label, state))
            if lineage == B:
                db.execute("INSERT INTO life_reminders(session_key,channel,content,due_at,status,claimed_at) "
                           "VALUES(%s,'qq','回执待核对',now(),'delivering',now())", (label,))
        db.execute("INSERT INTO sessions(id,session_id,role,content) VALUES(555,%s,'user','群聊记录')", (ids[3],))
        db.execute("INSERT INTO memories(id,kind,scope,content) VALUES(700,'user',NULL,'旧全局'),"
                   "(701,'user','conversation:group:122','多人共用')")
        db.execute("INSERT INTO life_reminders(channel,content,due_at) VALUES('local','未分配',now())")
        if lineage == A:
            db.execute("INSERT INTO partner_outbox(channel,target,body) VALUES('onebot','fixture','不得投递')")
            db.execute("INSERT INTO compaction_checkpoints(session_id,epoch,summary_text) VALUES(%s,1,'旧摘要')", (ids[0],))
        else:
            db.execute("INSERT INTO companion_muted VALUES('被撤回')")
    plan = dict(lineage=lineage, profiles=profiles)
    path = folder / "profile.json"
    path.write_text(json.dumps(plan, ensure_ascii=False, indent=2), encoding="utf8")
    return path, ids


def source_digest(conn):
    h = hashlib.sha256()
    for name in legacy.census(conn):
        stmt = psycopg.sql.SQL("SELECT to_jsonb(t)::text FROM public.{} t ORDER BY 1").format(
            psycopg.sql.Identifier(name))
        for row in conn.execute(stmt):
            h.update(row[0].encode() + b"\n")
    return h.hexdigest()


def desktop(binary, folder, green, external_id, message=None):
    # A fresh real process per request. The commands tested here must not
    # require inference, so the only configured model address is a closed port.
    url = f"postgres://{green['user']}:{green['password']}@127.0.0.1:{green['port']}/{green['dbname']}"
    env = dict(legacy.environment(green), HOME=str(folder), USERPROFILE=str(folder), DATABASE_URL=url,
               YQ_LLM_API_KEY="fixture", YQ_LLM_BASE_URL="http://127.0.0.1:1/v1", YQ_LLM_MODEL="fixture",
               YQ_USAGE_ENABLED="false", YQ_LIFE_ENABLED="false", YQ_CONTEXT_DISCOVERY="off")
    obj = {"kind": "chat" if message else "memories", "session": str(external_id), "input": message}
    proc = sp.run([str(binary), "desktop-stdio"], input=(json.dumps(obj) + "\n").encode(),
                  env=env, cwd=folder, stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=45, check=True)
    data = json.loads(proc.stdout.splitlines()[-1])
    if message is not None:
        if data["type"] != "done" or data["tools"] != 0:
            raise RuntimeError("desktop command did not finish offline")
        return data["text"]
    return [item["content"] for item in data["items"]]


def test_one(admin, binary, folder, lineage, code):
    start = time.monotonic()
    folder.mkdir()
    src = legacy.create_db(admin, code + "_old")
    with psycopg.connect(**src, autocommit=True) as db:
        baseline(db, lineage)
        mapping, ids = seed(db, lineage, folder)
        reader = "reader_" + code
        password = secrets.token_hex(32)
        db.execute(psycopg.sql.SQL("CREATE ROLE {} LOGIN PASSWORD {}").format(
            psycopg.sql.Identifier(reader), psycopg.sql.Literal(password)))
        db.execute(psycopg.sql.SQL("GRANT CONNECT ON DATABASE {} TO {}").format(
            psycopg.sql.Identifier(src["dbname"]), psycopg.sql.Identifier(reader)))
        db.execute(psycopg.sql.SQL("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {}").format(
            psycopg.sql.Identifier(reader)))
        db.execute(psycopg.sql.SQL("GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO {}").format(
            psycopg.sql.Identifier(reader)))
    src = dict(src, user=reader, password=password)
    with legacy.connect(src, readonly=True) as db:
        check(code + "_reader_cannot_update", not scalar(db, "SELECT has_table_privilege('sessions','UPDATE')"))
    os.environ.update(YQ_LEGACY_SOURCE_DSN=make_conninfo(**src), YQ_LEGACY_ADMIN_DSN=make_conninfo(**admin),
                      YQ_LEGACY_BACKUP_KEY=base64.b64encode(secrets.token_bytes(32)).decode())
    with legacy.connect(src, readonly=True) as db:
        before = source_digest(db)
        try:
            legacy.signature(db, B if lineage == A else A)
        except legacy.Reject:
            check(code + "_wrong_lineage_rejected", True)
        else:
            raise AssertionError("wrong lineage accepted")
    opts = argparse.Namespace(command="plan", mapping=mapping, maps=folder, lineage=lineage, writers_stopped=True,
                              archive=code + "_archive", green=code + "_green", output=folder / "output", binary=binary)
    plan = legacy.import_db(opts)
    profiles, _ = legacy.mapping(mapping, folder, lineage)
    check(code + "_preview", plan["eligible"]["sessions"] == 12 and plan["eligible"]["memories"] == 3)
    unsafe = json.loads(mapping.read_text(encoding="utf8"))
    unsafe["profiles"][0]["key"] = "group:122"
    bad = folder / "bad.json"
    bad.write_text(json.dumps(unsafe), encoding="utf8")
    try:
        legacy.mapping(bad, folder, lineage)
    except legacy.Reject:
        check(code + "_group_rejected", True)
    else:
        raise AssertionError("group accepted")
    existing = legacy.safe_json(folder / "sessions.json")
    (folder / "sessions.json").write_text(json.dumps({**existing, "group:999": str(ids[1])}), encoding="utf8")
    try:
        legacy.mapping(mapping, folder, lineage)
    except legacy.Reject:
        check(code + "_cross_map_alias_rejected", True)
    else:
        raise AssertionError("shared QQ alias accepted")
    (folder / "sessions.json").write_text(json.dumps(existing), encoding="utf8")
    opts.command = "upgrade"
    report = legacy.import_db(opts)
    check(code + "_same_projection", plan["eligible"] == report["imported"])
    check(code + "_all_versions", report["target_versions"] == 48)
    archive = dict(admin, dbname=opts.archive)
    green = dict(admin, dbname=opts.green)
    with legacy.connect(src, readonly=True) as db:
        check(code + "_source_intact", source_digest(db) == before)
    with legacy.connect(archive) as db:
        check(code + "_readonly", scalar(db, "SHOW transaction_read_only") == "on")
        check(code + "_rollback_exact", source_digest(db) == before)
        if lineage == A:
            check(code + "_outbox_archive_only", scalar(db, "SELECT count(*) FROM partner_outbox") == 1)
        else:
            check(code + "_legacy_view", scalar(db, "SELECT relkind FROM pg_class WHERE relname='companion_threads'") == "v")
    with legacy.connect(green) as db:
        check(code + "_current_table", scalar(db, "SELECT relkind FROM pg_class WHERE relname='companion_threads'") == "r")
        check(code + "_anchors", scalar(db, "SELECT count(*) FROM memory_anchors") == 3)
        check(code + "_conflicts", scalar(db, "SELECT count(*) FROM memory_conflicts WHERE status='rejected'") == 3)
        check(code + "_review", scalar(db, "SELECT count(*) FROM life_reminders WHERE status='review'") ==
              (3 if lineage == A else 6))
        check(code + "_inactive", scalar(db, "SELECT count(*) FROM life_reminders WHERE status IN ('pending','delivering')") == 0)
        check(code + "_no_traces", scalar(db, "SELECT count(*) FROM sessions WHERE tool_calls?'offer' OR "
                                          "tool_calls?'tool_trace' OR source_epoch IS NOT NULL") == 0)
        check(code + "_active_memory", scalar(db, "SELECT count(*) FROM memories WHERE vector_dims(embedding)=1024 "
                                             "AND embedding_model='fixture' AND content LIKE '当前事实 %%'") == 3)
        check(code + "_revisions", scalar(db, "SELECT count(*) FROM memory_revisions WHERE content='旧版修订'") == 3)
        check(code + "_long_history", scalar(db, "SELECT count(*) FROM sessions WHERE char_length(content)>8192 "
                                               "AND right(content,6)='保留有效尾注'") == 3)
        check(code + "_dependent_memory", scalar(db, "SELECT count(*) FROM memories WHERE meta->'source_ids'="
                                                    "jsonb_build_array(id)") == 3)
        check(code + "_foreign_missing_hidden_dependencies", scalar(db, "SELECT count(*) FROM memories WHERE content='错误引用'") == 0)
        check(code + "_no_private_leak", scalar(db, "SELECT count(*) FROM sessions WHERE content NOT LIKE '第二段对话%%' "
                                               "AND content NOT LIKE '原始收据%%' AND content NOT LIKE '已记住%%' AND content NOT LIKE '长文本%%'") == 0)
        check(code + "_clock", scalar(db, "SELECT count(*) FROM sessions WHERE "
                                      "created_at='2024-02-28 15:11:12.123456+00'") == 12)
        check(code + "_gin_terms", scalar(db, "SELECT count(*) FROM sessions WHERE '收据'=ANY(yq_context_terms(content))") == 3)
        check(code + "_identities", all(scalar(db, "SELECT count(*) FROM conversation_state WHERE session_id=%s "
                                               "AND channel=%s AND reminder_key=%s", (p["tid"], p["channel"], p["reminder"])) == 1
                                       and scalar(db, "SELECT content FROM memories WHERE scope=%s", (p["target"],))
                                       == "当前事实 " + str(i) for i, p in enumerate(profiles)))
        check(code + "_qq_maps", all(list(legacy.safe_json(opts.output / filename).values()) == [str(ids[i])]
                                     for i, filename in enumerate(legacy.MAP_FILES.values())))
        check(code + "_sequences", all(scalar(db, f"SELECT nextval(pg_get_serial_sequence('{table}','{col}'))>max({col}) FROM {table}")
                                         for table, col in (("sessions", "id"), ("memories", "id"),
                                                            ("memory_revisions", "revision_id"), ("memory_conflicts", "id"))))
    try:
        legacy.create_db(admin, opts.green)
    except psycopg.errors.DuplicateDatabase:
        check(code + "_existing_target_rejected", True)
    else:
        raise AssertionError("existing target accepted")
    legacy.migrate(binary, green)
    check(code + "_binary_reopen", True)
    check(code + "_desktop_memory", desktop(binary, folder, green, ids[2]) == ["当前事实 2"])
    check(code + "_desktop_cannot_read_qq", desktop(binary, folder, green, ids[0]) == [])
    check(code + "_desktop_quote", "7306" in desktop(binary, folder, green, ids[2], "/原文 #201"))
    desktop(binary, folder, green, ids[2], "/忘记 当前事实 2")
    desktop(binary, folder, green, ids[2], "/记住 恢复验证紫灯")
    check(code + "_desktop_erase_then_rewrite", desktop(binary, folder, green, ids[2]) == ["恢复验证紫灯"])
    # Deliberately abort after the first profile has already been copied.
    faulty = legacy.create_db(admin, code + "_fault")
    legacy.migrate(binary, faulty)
    with legacy.connect(src, readonly=True) as db:
        try:
            with legacy.connect(faulty) as dest:
                legacy.copy_all(db, dest, [profiles[0], profiles[0]], lineage)
        except psycopg.errors.UniqueViolation:
            pass
        else:
            raise AssertionError("expected transaction failure")
    with legacy.connect(faulty, readonly=True) as dest:
        check(code + "_atomic_rollback", all(scalar(dest, f"SELECT count(*) FROM {table}") == 0
                                           for table in ["conversation_state", *plan["eligible"]]))
    backup = opts.output / "legacy-v3.pgdump.aes"
    damaged = bytearray(backup.read_bytes())
    damaged[len(damaged)//2] ^= 1
    (folder / "damaged").write_bytes(damaged)
    from cryptography.exceptions import InvalidTag
    try:
        legacy.restore(admin, code + "_invalid", folder / "damaged")
    except InvalidTag:
        check(code + "_tamper_rejected", True)
    else:
        raise AssertionError("altered backup accepted")
    if code=="partner":
        restore_name = code + "_disaster"
        sp.run([sys.executable, "-B", str(Path(legacy.__file__).resolve()), "restore",
                "--lineage", lineage, "--archive", restore_name, "--backup", str(backup)],
               check=True, stdout=sp.DEVNULL)
        with legacy.connect(dict(admin, dbname=restore_name)) as copy:
            check(code + "_independent_cli_restore", scalar(copy, "SHOW transaction_read_only") == "on"
                  and source_digest(copy) == before)
    with legacy.connect(admin) as db:
        check(code + "_no_db_from_invalid_archive", not scalar(db, "SELECT EXISTS(SELECT FROM pg_database WHERE datname=%s)",
                                                               (code + "_invalid",)))
    SUMMARY[code] = dict(lineage=lineage, source_versions=report["source_versions"], target_versions=report["target_versions"],
                         elapsed_seconds=round(time.monotonic()-start, 3), imported=report["imported"])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("output", type=Path)
    args = p.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    root.mkdir(exist_ok=False, parents=True)
    for k in list(os.environ):
        if k.upper().startswith(("PG", "DATABASE_URL", "YQ_", "YUNQI_")):
            os.environ.pop(k)
    SUMMARY.update(binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(), checks=[],
                   synthetic_only=True, completed=False, server_stopped=False)
    res = root / "results.json"

    def save():
        res.write_text(json.dumps(SUMMARY, indent=2, ensure_ascii=False), encoding="utf8")

    save()
    with tempfile.TemporaryDirectory(prefix="pg-fixture-", dir=root) as folder:
        home = Path(folder)
        data = home / "data"
        password = secrets.token_hex(32)
        key = home / "init"
        key.write_text(password + "\n", encoding="ascii")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        admin = dict(user="hc_legacy", host="127.0.0.1", port=str(port), dbname="postgres", password=password)
        env = legacy.environment(admin)
        env.update(HOME=folder, USERPROFILE=folder)
        def run(*cmd):
            sp.run(cmd, env=env, cwd=folder, check=True, stdin=sp.DEVNULL, stdout=sp.DEVNULL, timeout=300)
        run("initdb", "-D", str(data), "-U", "hc_legacy", "-A", "scram-sha-256",
            "--pwfile=" + str(key), "-E", "UTF8", "--locale=C", "--no-sync")
        key.unlink()
        run("pg_ctl", "-D", str(data), "-l", str(home/"pg.log"), "-o",
            f"-h 127.0.0.1 -p {port} -c shared_buffers=32MB -c max_connections=14", "-w", "start")
        try:
            with legacy.connect(admin) as db:
                SUMMARY.update(postgres=scalar(db, "SHOW server_version"),
                               vector=scalar(db, "SELECT default_version FROM pg_available_extensions WHERE name='vector'"))
            for code, lineage in [("partner", A), ("companion", B)]:
                print(code, "starting", flush=True)
                test_one(admin, binary, home / code, lineage, code)
                save()
            SUMMARY["completed"] = True
        finally:
            run("pg_ctl", "-D", str(data), "-m", "fast", "-w", "stop")
            SUMMARY["server_stopped"] = True
            save()
    print("verified", len(SUMMARY["checks"]), flush=True)


if __name__ == "__main__":
    main()
