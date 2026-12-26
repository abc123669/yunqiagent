"""Read a pinned 3.0 release, verify an encrypted recovery copy, populate a NEW RC4 database.

Only operator-approved records are eligible. There is no in-place or overwrite mode.
See docs/rc4-legacy.md. Secrets come from the process environment, never arguments.
"""
import argparse
import base64
from collections import defaultdict, deque
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile
import unicodedata
import uuid

import psycopg
from psycopg import sql
from psycopg.conninfo import conninfo_to_dict
from psycopg.types.json import Jsonb
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

PINS = json.loads(Path(__file__).with_name("rc4_legacy_checksums.json").read_text(encoding="utf8"))
MAGIC = b"YQ4PG01\0"
CHUNK = 256 * 1024
SERVER_VARS = {"host", "port", "dbname", "user", "password", "sslmode", "sslrootcert", "sslcert", "sslkey"}
ORIGINS = {"onebot": "onebot", "qqofficial": "official", "repl": "repl", "desktop": "desktop", "tui": "tui"}
MAP_FILES = {"onebot": "sessions.json", "qqofficial": "official_sessions.json"}


class Reject(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Reject(reason)


def private(path, raw):
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as f:
        f.write(raw)


def safe_json(path):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), "duplicate mapping key")
        return obj
    return json.loads(path.read_text(encoding="utf-8-sig"), object_pairs_hook=unique)


def endpoint(variable):
    params = conninfo_to_dict(os.environ[variable])
    require(set(params) <= SERVER_VARS and all(params.get(k) for k in ("dbname", "user", "host", "port")),
            "use a single explicit PostgreSQL endpoint")
    require("," not in params["host"] and params["port"].isdigit(), "ambiguous endpoint")
    if params["host"] not in ("127.0.0.1", "::1", "localhost") and not params["host"].startswith("/"):
        require(params.get("sslmode") == "verify-full", "remote databases require verify-full TLS")
    return params


def environment(params):
    env = {k: v for k, v in os.environ.items() if k.upper() in
           {"PATH", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "TEMP", "TMP", "PATHEXT", "COMSPEC"}}
    env.update({("PGDATABASE" if k == "dbname" else "PG" + k.upper()): str(v) for k, v in params.items()})
    env["PGCLIENTENCODING"] = "UTF8"
    return env


def connect(params, *, readonly=False, autocommit=False):
    opts = "-c client_encoding=UTF8 -c TimeZone=UTC -c lock_timeout=30s -c search_path=pg_catalog,public"
    if readonly:
        opts += " -c default_transaction_read_only=on -c default_transaction_isolation=repeatable\\ read"
    return psycopg.connect(**params, options=opts, autocommit=autocommit, connect_timeout=15)


def signature(db, lineage):
    require(lineage in PINS, "unknown lineage")
    expected = PINS[lineage]["checksums"]
    rows = db.execute("SELECT version,success,checksum FROM public._sqlx_migrations ORDER BY version").fetchall()
    require(len(expected) == len(rows), "incomplete or newer migration history")
    for i, (version, success, checksum) in enumerate(rows, 1):
        require(version == i and success and bytes(checksum).hex() in expected[str(i)],
                f"unknown or dirty migration {i}")
    return len(rows)


def census(db):
    result = {}
    for (name,) in db.execute(
            "SELECT relname FROM pg_class WHERE relnamespace='public'::regnamespace "
            "AND relkind IN ('r','p') AND NOT relispartition ORDER BY relname").fetchall():
        result[name] = db.execute(sql.SQL("SELECT count(*) FROM public.{}").format(sql.Identifier(name))).fetchone()[0]
    return result


def core_snapshot(db):
    # Read back full stored rows, not merely row counts. UTC serialization is
    # shared across both snapshots and sorting uses stable primary keys.
    digest = hashlib.sha256()
    for table, order in (("_sqlx_migrations", "version"), ("sessions", "id"), ("memories", "id,created_at"),
                         ("memory_revisions", "revision_id"), ("memory_anchors", "id"),
                         ("memory_conflicts", "id"), ("life_reminders", "id")):
        digest.update(table.encode() + b"\n")
        for (body,) in rows(db, f"SELECT to_jsonb(t)::text FROM public.{table} t ORDER BY {order}"):
            digest.update(body.encode() + b"\n")
    return digest.digest()


def create_db(admin, name):
    require(re.fullmatch(r"[a-z][a-z0-9_]{2,60}", name), "invalid new database name")
    ident = sql.Identifier(name)
    with connect(admin, autocommit=True) as db:
        # No existing database can pass CREATE. Prevent startup connections until ACLs are set.
        db.execute(sql.SQL("CREATE DATABASE {} TEMPLATE template0 ENCODING 'UTF8' ALLOW_CONNECTIONS false").format(ident))
        db.execute(sql.SQL("REVOKE CONNECT ON DATABASE {} FROM PUBLIC").format(ident))
        db.execute(sql.SQL("ALTER DATABASE {} ALLOW_CONNECTIONS true").format(ident))
    return {**admin, "dbname": name}


def key():
    value = base64.b64decode(os.environ["YQ_LEGACY_BACKUP_KEY"], validate=True)
    require(len(value) == 32, "expected a base64 encoded random 32-byte backup key")
    return value


def dump_snapshot(params, db, output):
    snapshot = db.execute("SELECT pg_export_snapshot()").fetchone()[0]
    nonce = os.urandom(12)
    enc = Cipher(algorithms.AES(key()), modes.GCM(nonce)).encryptor()
    enc.authenticate_additional_data(MAGIC)
    env = environment(params)
    env["PGOPTIONS"] = "-c default_transaction_read_only=on"
    cmd = ["pg_dump", "--format=custom", "--no-password", "--snapshot=" + snapshot]
    partial = output.with_suffix(".partial")
    digest = hashlib.sha256()
    with os.fdopen(os.open(partial, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as f:
        def write(data):
            digest.update(data)
            f.write(data)
        write(MAGIC + nonce)
        with sp.Popen(cmd, env=env, stdout=sp.PIPE, stdin=sp.DEVNULL, stderr=sp.DEVNULL) as proc:
            try:
                for block in iter(lambda: proc.stdout.read(CHUNK), b""):
                    write(enc.update(block))
                require(proc.wait() == 0, "pg_dump failed")
            except BaseException:
                proc.kill()
                raise
        write(enc.finalize() + enc.tag)
        f.flush()
        os.fsync(f.fileno())
    require(not output.exists(), "backup already exists")
    partial.rename(output)
    return digest.hexdigest()


def decrypt(f, sink=None):
    f.seek(0)
    require(f.read(len(MAGIC)) == MAGIC, "invalid backup")
    nonce = f.read(12)
    end = f.seek(-16, os.SEEK_END)
    tag = f.read(16)
    f.seek(len(MAGIC) + 12)
    dec = Cipher(algorithms.AES(key()), modes.GCM(nonce, tag)).decryptor()
    dec.authenticate_additional_data(MAGIC)
    while f.tell() < end:
        data = f.read(min(CHUNK, end - f.tell()))
        require(data, "truncated backup")
        raw = dec.update(data)
        if sink:
            sink.write(raw)
    dec.finalize()


def restore(admin, name, path):
    with path.open("rb") as f:
        decrypt(f)  # authenticate the entire file before running any archived SQL
        dst = create_db(admin, name)
        with sp.Popen(["pg_restore", "--no-owner", "--no-acl", "--exit-on-error", "--single-transaction",
                       "--no-password", "--dbname=" + name], env=environment(dst), stdin=sp.PIPE,
                      stdout=sp.DEVNULL, stderr=sp.DEVNULL) as proc:
            try:
                decrypt(f, proc.stdin)
                proc.stdin.close()
                require(proc.wait() == 0, "pg_restore failed")
            except BaseException:
                proc.kill()
                raise
    with connect(admin, autocommit=True) as db:
        db.execute(sql.SQL("ALTER DATABASE {} SET default_transaction_read_only=on").format(sql.Identifier(name)))
    return dst


def migrate(binary, params):
    from urllib.parse import quote, urlencode
    host = params["host"]
    require(not host.startswith("/"), "use a TCP destination for the RC4 executable")
    path = "[" + host + "]" if ":" in host else host
    url = ("postgres://" + quote(params["user"], safe="") + ":" + quote(params.get("password", ""), safe="")
           + "@" + path + ":" + params["port"] + "/" + quote(params["dbname"], safe=""))
    tls = {k: v for k, v in params.items() if k.startswith("ssl")}
    if tls:
        url += "?" + urlencode(tls)
    with tempfile.TemporaryDirectory() as home:
        child = dict(environment(params), DATABASE_URL=url, HOME=home, USERPROFILE=home,
                     YQ_LIFE_ENABLED="false", YQ_USAGE_ENABLED="false")
        result = sp.run([str(binary.resolve(strict=True)), "migrate"], cwd=home, env=child,
                        stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        require(result.returncode == 0, "RC4 migrate failed")


def norm(text):
    return "".join(ch for ch in unicodedata.normalize("NFKC", text or "").casefold()
                   if not ch.isspace() and ch not in "\u200b\u200c\u200d\ufeff·「」“”『』")


def mapping(path, source_maps, lineage):
    plan = safe_json(path)
    require(set(plan) == {"lineage", "profiles"} and plan["lineage"] == lineage
            and isinstance(plan["profiles"], list) and plan["profiles"], "invalid mapping header")
    seen, scopes, targets = set(), set(), set()
    profiles = []
    outputs = {}
    identities = {}
    used = {p.get("channel") for p in plan["profiles"]}
    for channel, filename in MAP_FILES.items():
        if channel not in used and not (source_maps / filename).exists():
            continue
        for label, value in safe_json(source_maps / filename).items():
            identities.setdefault(uuid.UUID(value), []).append((channel, label))
    for p in plan["profiles"]:
        require(set(p) == {"source_session", "channel", "key", "owner_verified", "allow_unmarked",
                           "history_ranges", "scopes", "exclude", "revisions", "anchors", "reminders"},
                "mapping fields missing or misspelled")
        require(p["owner_verified"] is True and all(type(p[field]) is bool for field in
                ("allow_unmarked", "revisions", "anchors", "reminders")), "explicit ownership and switches required")
        sid = uuid.UUID(p["source_session"])
        channel, label = p["channel"], p["key"]
        require(channel in ORIGINS and sid not in seen, "duplicate or unsupported source")
        seen.add(sid)
        tid = sid
        if channel in MAP_FILES:
            pattern = r"private:[1-9][0-9]{0,18}" if channel == "onebot" else r"qqc2c:[A-Za-z0-9_.-]{1,110}"
            require(re.fullmatch(pattern, label), "only individual QQ peers can be mapped")
            filename = MAP_FILES[channel]
            require(identities.get(sid) == [(channel, label)], "QQ source session missing, shared or mismatched")
            outputs.setdefault(filename, {})[label] = str(tid)
        else:
            require(sid not in identities and label == f"{channel}:{sid}", "local key conflicts with its source session")
            if channel in ("desktop", "tui"):
                tid = uuid.uuid5(uuid.NAMESPACE_URL, f"yunqiagent-local:{channel}:{sid}")
        require(tid not in targets, "two owners cannot share a destination")
        targets.add(tid)
        require(isinstance(p["history_ranges"], list) and all(
            isinstance(pair, list) and len(pair) == 2 and all(type(v) is int for v in pair)
            and 0 < pair[0] <= pair[1] for pair in p["history_ranges"]), "expected inclusive ID ranges")
        require(isinstance(p["exclude"], list) and all(isinstance(v, str) and norm(v) for v in p["exclude"]),
                "empty or invalid exclusion")
        require(isinstance(p["scopes"], list), "scopes must be a list")
        for scope in p["scopes"]:
            require(scope in {f"conversation:{label}", f"conversation:{channel}:{sid}"} and scope not in scopes,
                    "unbound, repeated or global memory scope")
            scopes.add(scope)
        profiles.append(dict(p, sid=sid, tid=tid, target=f"conversation:{channel}:{tid}",
                             reminder=label if channel in MAP_FILES else f"{channel}:{tid}"))
    return profiles, outputs


def rows(db, query, params=()):
    with db.cursor(name="legacy_" + uuid.uuid4().hex) as cursor:
        cursor.itersize = 128
        cursor.execute(query, params)
        yield from cursor


def active(meta):
    return (isinstance(meta, dict) and meta.get("lifecycle", "active") == "active"
            and not any(meta.get(k) for k in ("deleted", "deleted_at", "forgotten", "archived_at", "withdrawn", "muted", "veiled",
                                               "revoked", "superseded_by", "tombstone", "hidden")))


def provenance(meta):
    checked = meta.get("verification") == "confirmed" and meta.get("source") in {"user", "operator"}
    return Jsonb({"source": "legacy_v3", "verification": "confirmed" if checked else "unverified"})


def visibility(src, p, partner):
    denied = set(map(norm, p["exclude"]))
    rejected = set()
    if not partner:
        require(not src.execute("SELECT EXISTS(SELECT FROM sessions WHERE session_id=%s AND role='user' "
                                "AND companion_origin IS NOT NULL AND companion_origin<>%s)",
                                (p["sid"], ORIGINS[p["channel"]])).fetchone()[0], "mixed source origins")
        denied.update(norm(t) for (t,) in rows(src, "SELECT topic FROM companion_quiet_topics"))
        # Old source rows can already have been deleted. A withdrawn or
        # missing head must not revive a topic through a second derived store.
        for topic, target in rows(src, """
            SELECT e.topic,e.target FROM companion_events e LEFT JOIN companion_sources s USING(turn_no)
            LEFT JOIN companion_heads h USING(turn_no)
            LEFT JOIN companion_veiled v USING(turn_no)
            WHERE v.turn_no IS NOT NULL OR s.turn_no IS NULL
               OR (h.turn_no IS NOT NULL AND e.state IN ('withdrawn','cancelled'))"""):
            denied.update((norm(topic), norm(target)))
        # Never promote an obsolete decision, a hidden episode, a broken reference or
        # a revoked head simply because its raw source message is still in sessions.
        for sid, quote in rows(src, """
            SELECT e.source_id,s.quote FROM companion_events e JOIN sessions m ON m.id=e.source_id
            LEFT JOIN companion_sources s USING(turn_no)
            LEFT JOIN companion_heads h USING(turn_no)
            LEFT JOIN companion_veiled v USING(turn_no)
            WHERE m.session_id=%s AND (s.turn_no IS NULL OR v.turn_no IS NOT NULL
                OR (e.lane<>'episode' AND h.turn_no IS NULL) OR e.state IN ('withdrawn','cancelled')
                OR e.topic IN (SELECT topic FROM companion_quiet_topics)
                OR e.target IN (SELECT topic FROM companion_quiet_topics))""", (p["sid"],)):
            rejected.add(sid)
            if quote:
                denied.add(norm(quote))
    for text, meta, live in rows(src, "SELECT content,meta,expires_at IS NULL OR expires_at>now() "
                                      "FROM memories WHERE scope=ANY(%s::text[])", (p["scopes"],)):
        if not live or not active(meta or {}):
            denied.add(norm(text))
            if isinstance(meta, dict):
                refs = meta.get("source_ids", [])
                if isinstance(refs, list):
                    rejected.update(i for i in refs if type(i) is int)
                if type(meta.get("source_id")) is int:
                    rejected.add(meta["source_id"])
    denied.discard("")

    def hidden(text):
        if not denied:
            return False
        value = norm(text)
        return any(item in value for item in denied)

    return rejected, hidden


def admitted(history, index):
    return any(a <= index <= b for a, b in history)


def references(meta):
    # Positive nodes are session rows, negative nodes are memories. Legacy
    # bigint sequences are positive. ID 0 is a permanent rejection marker.
    if meta is None:
        return set()
    if isinstance(meta, list):
        return {r for entry in meta for r in references(entry)}
    if not isinstance(meta, dict):
        return {0}
    deps = set()
    for prefix, sign in (("source", 1), ("memory", -1)):
        key = prefix + "_id"
        refs = meta.get(key + "s", [])
        if not isinstance(refs, list) or len(refs) > 512:
            return {0}
        if key in meta:
            refs = [*refs, meta[key]]
        for i in refs:
            if type(i) is not int or i < 1:
                return {0}
            deps.add(i * sign)
    return deps


def evidence(meta, historical=False):
    result = Jsonb({"delivery": "legacy_history"}) if historical else provenance(meta)
    for ref in sorted(references(meta)):
        result.obj.setdefault("source_ids" if ref > 0 else "memory_ids", []).append(abs(ref))
    return result


def eligible_graph(src, p, partner, rejected, hidden):
    """Admit a reference only after all its parents were admitted for THIS principal.

    Process the dependency graph in topological order. Foreign IDs, cycles, missing
    parents and hidden tool evidence can never bootstrap a visible descendant.
    """
    admitted_ids = set()
    pending, waiting = {}, defaultdict(list)
    ready = deque()

    def submit(node, deps):
        if not deps:
            ready.append(node)
            return
        pending[node] = len(deps)
        for parent in deps:
            waiting[parent].append(node)

    anchor = None
    origin = "NULL::text,NULL::uuid" if partner else "companion_origin,companion_import"
    for i, role, text, created, meta, source, imported in rows(src, f"""
        SELECT id,role,content,created_at,tool_calls,{origin}
        FROM sessions WHERE session_id=%s ORDER BY id""", (p["sid"],)):
        # The entire caption and serialized evidence are checked, never just
        # the first 8 KiB covered by a historical search index.
        blocked = (i <= 0 or i in rejected or imported is not None or not created
                   or not admitted(p["history_ranges"], i) or hidden(text)
                   or (meta is not None and hidden(json.dumps(meta, ensure_ascii=False)))
                   or (isinstance(meta, dict) and (not active(meta)
                       or meta.get("delivery", "accepted") not in ("accepted", "delivered"))))
        deps = references(meta)
        if role == "user":
            anchor = i if (not blocked and text and (source == ORIGINS[p["channel"]]
                             or (source is None and p["allow_unmarked"]))) else None
        elif blocked or role not in ("tool", "assistant"):
            anchor = None
        if anchor is None:
            continue
        if role == "tool":
            # Tool protocol never crosses the boundary. If it names any
            # source we cannot verify, stop the turn rather than orphaning an answer.
            if deps:
                anchor = None
            continue
        if role == "assistant":
            deps.add(anchor)
        if text:
            submit(i, deps)
            anchor = i
    for i, kind, text, meta in rows(src, """
          SELECT id,kind,content,meta FROM memories WHERE scope=ANY(%s::text[])
          AND (expires_at IS NULL OR expires_at>now())""", (p["scopes"],)):
        meta = meta or {}
        if i > 0 and kind in ("user", "env", "skill") and active(meta) and not hidden(text):
            if not hidden(json.dumps(meta, ensure_ascii=False)):
                submit(-i, references(meta))
    while ready:
        parent = ready.popleft()
        admitted_ids.add(parent)
        for child in waiting.pop(parent, ()):
            pending[child] -= 1
            if not pending[child]:
                ready.append(child)
    return admitted_ids


def transfer(src, dst, p, partner):
    rejected, hidden = visibility(src, p, partner)
    parent, key, scope = p["sid"], p["key"], p["target"]
    allowed = eligible_graph(src, p, partner, rejected, hidden)
    allowed_memory = set()
    counts = {}
    if dst:
        dst.execute("INSERT INTO conversation_state(session_id,channel,reminder_key) VALUES(%s,%s,%s)",
                    (p["tid"], p["channel"], p["reminder"]))

    def history():
        for i, role, text, created, meta in rows(src, """
            SELECT id,role,content,created_at,tool_calls FROM sessions WHERE session_id=%s ORDER BY id""", (parent,)):
            if i > 0 and i in allowed:
                yield i, p["tid"], role, text, evidence(meta, historical=True), created

    def memories():
        for i, kind, text, importance, created, updated, expiry, meta, embedding, model in rows(src, """
              SELECT id,kind,content,importance,created_at,updated_at,expires_at,meta,embedding::text,embedding_model
              FROM memories WHERE scope=ANY(%s::text[]) AND (expires_at IS NULL OR expires_at>now())
              ORDER BY id,created_at""", (p["scopes"],)):
            if i > 0 and -i in allowed:
                allowed_memory.add((i, created))
                yield i, kind, scope, text, importance, created, updated, expiry, evidence(meta or {}), embedding, model

    def revisions():
        if p["revisions"]:
            for rid, mid, created, body, meta, when in rows(src, """
                SELECT r.revision_id,r.memory_id,r.memory_created_at,r.content,r.meta,r.superseded_at
                FROM memory_revisions r JOIN memories m ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at)
                WHERE m.scope=ANY(%s::text[]) ORDER BY r.revision_id""", (p["scopes"],)):
                if ((mid, created) in allowed_memory and active(meta or {}) and not hidden(body)
                        and not hidden(json.dumps(meta, ensure_ascii=False)) and references(meta) <= allowed):
                    yield rid, mid, created, body, evidence(meta or {}), when

    def conflicts():
        if p["revisions"]:
            for item in rows(src, """
                SELECT c.id,c.old_memory_id,c.new_content,c.reason,c.status,c.created_at,m.created_at
                FROM memory_conflicts c JOIN memories m ON c.old_memory_id=m.id
                WHERE m.scope=ANY(%s::text[]) AND c.status IN ('resolved','accepted','rejected')
                AND NOT EXISTS (SELECT FROM memories other WHERE other.id=m.id AND other.created_at<>m.created_at)
                ORDER BY c.id""", (p["scopes"],)):
                if (item[1], item[-1]) in allowed_memory and not hidden(item[2]) and not hidden(item[3]):
                    yield item[:-1]

    def anchors():
        if p["anchors"]:
            for item in rows(src, """
                SELECT id,entity,summary,anchor_kind,emotional_weight,cooldown_hours,last_mentioned_at,resolved,created_at
                FROM memory_anchors WHERE scope=ANY(%s::text[]) AND NOT resolved ORDER BY id""",
                             ([key, *p["scopes"]],)):
                if not hidden(item[1]) and not hidden(item[2]):
                    yield (*item, scope)

    def reminders():
        if p["reminders"]:
            for i, channel, content, due, status, delivered, created in rows(src, """
                    SELECT id,channel,content,due_at,status,delivered_at,created_at FROM life_reminders
                    WHERE session_key=%s ORDER BY id""", (key,)):
                if not hidden(content):
                    yield (i, p["reminder"], channel, content, due,
                           status if status in ("delivered", "cancelled") else "review", delivered, created)

    def copy(table, columns, stream, where, order, arg):
        def update(digest, item):
            def convert(v):
                if isinstance(v, Jsonb):
                    return v.obj
                return str(v)
            digest.update(json.dumps(item, sort_keys=True, default=convert, ensure_ascii=False).encode() + b"\n")

        count = 0
        if not dst:
            count = sum(1 for _ in stream)
        else:
            before = hashlib.sha256()
            with dst.cursor() as cursor, cursor.copy(f"COPY public.{table} ({columns}) FROM STDIN") as pipe:
                for item in stream:
                    update(before, item)
                    pipe.write_row(item)
                    count += 1
            after = hashlib.sha256()
            projected = columns.replace(",embedding,", ",embedding::text,")
            for item in rows(dst, f"SELECT {projected} FROM public.{table} WHERE {where} ORDER BY {order}", (arg,)):
                update(after, item)
            require(before.digest() == after.digest(), "readback mismatch in " + table)
        counts[table] = count

    copy("sessions", "id,session_id,role,content,tool_calls,created_at", history(), "session_id=%s", "id", p["tid"])
    copy("memories", "id,kind,scope,content,importance,created_at,updated_at,expires_at,meta,embedding,embedding_model",
         memories(), "scope=%s", "id,created_at", scope)
    copy("memory_revisions", "revision_id,memory_id,memory_created_at,content,meta,superseded_at", revisions(),
         "(memory_id,memory_created_at) IN (SELECT id,created_at FROM memories WHERE scope=%s)", "revision_id", scope)
    copy("memory_conflicts", "id,old_memory_id,new_content,reason,status,created_at", conflicts(),
         "old_memory_id IN (SELECT id FROM memories WHERE scope=%s)", "id", scope)
    copy("memory_anchors", "id,entity,summary,anchor_kind,emotional_weight,cooldown_hours,last_mentioned_at,resolved,created_at,scope",
         anchors(), "scope=%s", "id", scope)
    copy("life_reminders", "id,session_key,channel,content,due_at,status,delivered_at,created_at",
         reminders(), "session_key=%s", "id", p["reminder"])
    require(sum(counts.values()), "no eligible records for a mapped identity")
    return counts


def copy_all(src, dst, profiles, lineage):
    totals = {}
    # The old memory PK is composite, but legacy dependency arrays carry only
    # the numeric ID. Ambiguous numbers cannot authorize any data projection.
    require(not src.execute("SELECT EXISTS(SELECT id FROM memories GROUP BY id HAVING count(*)>1)").fetchone()[0],
            "duplicate legacy memory IDs require separate reconciliation")
    for p in profiles:
        for name, n in transfer(src, dst, p, lineage == "feat/v3.0").items():
            totals[name] = totals.get(name, 0) + n
    if dst:
        for table, col in (("sessions", "id"), ("memories", "id"), ("memory_revisions", "revision_id"),
                           ("memory_conflicts", "id")):
            if totals[table]:
                dst.execute(f"SELECT setval(pg_get_serial_sequence('public.{table}','{col}'),"
                            f"greatest(max({col}),1),true) FROM public.{table}")
        require(not dst.execute("SELECT EXISTS(SELECT FROM life_reminders WHERE status IN ('pending','delivering')) "
                                "OR EXISTS(SELECT FROM sessions WHERE source_epoch IS NOT NULL OR role NOT IN ('user','assistant')) "
                                "OR EXISTS(SELECT FROM distributed_tasks) OR EXISTS(SELECT FROM hub_tasks) "
                                "OR EXISTS(SELECT FROM action_receipts) OR EXISTS(SELECT FROM companion_consent) "
                                "OR EXISTS(SELECT FROM context_links)").fetchone()[0], "unsafe active state")
    return totals


def import_db(args):
    if args.command == "restore":
        dst = restore(endpoint("YQ_LEGACY_ADMIN_DSN"), args.archive, args.backup)
        with connect(dst, readonly=True) as archive:
            signature(archive, args.lineage)
        return {"restored_read_only": True}
    src_params = endpoint("YQ_LEGACY_SOURCE_DSN")
    profiles, outputs = mapping(args.mapping, args.maps, args.lineage)
    with connect(src_params, readonly=True) as src:
        require(src.execute("SHOW transaction_read_only").fetchone()[0] == "on" and
                src.execute("SHOW transaction_isolation").fetchone()[0] == "repeatable read", "unsafe snapshot")
        source_versions = signature(src, args.lineage)
        counts = census(src)
        result = dict(lineage=args.lineage, commit=PINS[args.lineage]["commit"], source_versions=source_versions,
                      profiles=len(profiles), source_read_only=True, source_rows=counts)
        if args.command == "plan":
            result.update(eligible=copy_all(src, None, profiles, args.lineage))
            return result
        require(args.writers_stopped, "stop writers before creating the cutover snapshot")
        admin = endpoint("YQ_LEGACY_ADMIN_DSN")
        require(args.green != args.archive and not {args.archive, args.green} & {src_params["dbname"], admin["dbname"]},
                "source, archive and green must be different")
        with connect(admin, readonly=True) as catalog:
            require(not catalog.execute("SELECT EXISTS(SELECT FROM pg_database WHERE datname=ANY(%s::text[]))",
                                        ([args.green, args.archive],)).fetchone()[0], "destination already exists")
        args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
        backup = args.output / "legacy-v3.pgdump.aes"
        result["backup_sha256"] = dump_snapshot(src_params, src, backup)
        copy_params = restore(admin, args.archive, backup)
        with connect(copy_params, readonly=True) as archive:
            require(census(archive) == counts and signature(archive, args.lineage) == source_versions
                    and core_snapshot(src) == core_snapshot(archive), "backup restoration mismatch")
        result["verified_restore"] = True
        target = create_db(admin, args.green)
        migrate(args.binary, target)
        with connect(target) as dst:
            result["target_versions"] = signature(dst, "RC4")
            result["binary_sha256"] = hashlib.sha256(args.binary.read_bytes()).hexdigest()
            for name in ("sessions", "memories", "conversation_state", "life_reminders", "memory_anchors",
                         "memory_revisions", "memory_conflicts"):
                dst.execute(sql.SQL("LOCK TABLE public.{} IN ACCESS EXCLUSIVE MODE").format(sql.Identifier(name)))
                require(not dst.execute(sql.SQL("SELECT EXISTS(SELECT FROM public.{})").format(
                        sql.Identifier(name))).fetchone()[0], "target must be empty")
            result["imported"] = copy_all(src, dst, profiles, args.lineage)
            result["readback_verified"] = True
    # Only publish mapping files after the transaction commits, never under a running bot's HOME.
    for filename, values in outputs.items():
        private(args.output / filename, json.dumps(values, indent=2).encode())
    private(args.output / "verified.json", json.dumps(result, indent=2).encode())
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for mode in ("plan", "upgrade", "restore"):
        p = sub.add_parser(mode)
        p.add_argument("--lineage", choices=("feat/v3.0", "yunqiagent-3.0"), required=True)
        if mode != "restore":
            p.add_argument("--mapping", required=True, type=Path)
            p.add_argument("--maps", type=Path, required=True, help="directory with original QQ identity maps")
        if mode != "plan":
            p.add_argument("--archive", required=True, help="name of a new, unused PostgreSQL database")
        if mode == "upgrade":
            p.add_argument("--binary", type=Path, required=True)
            p.add_argument("--green", required=True)
            p.add_argument("--output", required=True, type=Path)
            p.add_argument("--writers-stopped", action="store_true")
        if mode == "restore":
            p.add_argument("--backup", type=Path, required=True)
    args = parser.parse_args()
    try:
        for name in list(os.environ):
            if name.upper().startswith("PG"):
                os.environ.pop(name)
        data = import_db(args)
        print(json.dumps(data, sort_keys=True))
        return 0
    except Exception as exc:
        # A libpq/COPY exception may contain message text or a DSN. Do not echo it.
        reason = str(exc) if isinstance(exc, Reject) else type(exc).__name__
        print("Stopped. Do not switch traffic. " + reason, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
