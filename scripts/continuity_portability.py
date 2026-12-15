#!/usr/bin/env python3
"""Extra recovery proof for YunqiAgent's source-backed timeline.

Disposable local pgvector clusters A and B. No network services beyond loopback,
no production configuration, and no model or real messaging account. Invoke from
a patched checkout with PYTHONPATH=scripts. See accompanying README.
"""
import argparse
from contextlib import contextmanager
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import tempfile
import threading

from continuity_replay import Capture, Run, invoke
from isolated_pg import fingerprint


@contextmanager
def cluster(root, name, server, binary):
    home = root / name
    home.mkdir(mode=0o700)
    data = home / "data"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = str(sock.getsockname()[1])
    # Only authenticate against this newly created cluster. The per-run random
    # password never appears in command lines, output or the archived report.
    password = secrets.token_hex(24)
    pwfile = home / "init"
    pwfile.write_text(password + "\n")
    pwfile.chmod(0o600)
    user, db = "yq_fixture", "continuity_restore"
    env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH") if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), PGHOST="127.0.0.1", PGPORT=port,
               PGUSER=user, PGPASSWORD=password, RUST_LOG="error", YQ_USAGE_ENABLED="0",
               DATABASE_URL=f"postgres://{user}:{password}@127.0.0.1:{port}/{db}",
               YQ_LLM_API_KEY="synthetic-fixture", YQ_LLM_TIMEOUT_SECS="5",
               YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
               YQ_LLM_MODEL="recorder", YQ_LIFE_ENABLED="0")
    invoke(["initdb", "-D", str(data), "-U", user, "--no-locale", "-E", "UTF8",
            "--auth-local=scram-sha-256", "--auth-host=scram-sha-256",
            "--pwfile=" + str(pwfile)], env, home)
    pwfile.unlink()
    ctl = ["pg_ctl", "-D", str(data), "-w"]
    invoke(ctl + ["-l", str(home/"postgres.log"), "-o",
                  f"-h 127.0.0.1 -p {port} -c unix_socket_directories='' -c jit=off", "start"], env, home)
    try:
        invoke(["createdb", db], env, home)
        yield Run(binary, env, home, db, server)
    finally:
        invoke(ctl + ["stop", "-m", "fast"], env, home)


def digest(run):
    tables = [("sessions", "id"), ("companion_events", "turn_no"),
              ("companion_heads", "topic,lane,facet"), ("companion_muted", "topic")]
    values = {}
    for table, order in tables:
        lines = run.sql(f"SELECT to_jsonb(t)::text FROM {table} t ORDER BY {order};")
        values[table] = dict(rows=len(lines.splitlines()),
                             sha256=hashlib.sha256(lines.encode()).hexdigest())
    values["companion_turn_order"] = run.sql("SELECT last_value FROM companion_turn_order;")
    return values


def version(run):
    return int(run.sql("SELECT max(version) FROM _sqlx_migrations;"))


def main():
    if not __debug__:
        raise RuntimeError("Run without -O; this test uses assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if os.geteuid() == 0:
        parser.error("PostgreSQL initdb requires an unprivileged user.")
    report = {"scope": "Two fresh isolated pgvector clusters on one host, full logical dump and restore, synthetic sessions; no actual QQ, model call, machine failure or power cut."}
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Capture) as recorder:
        recorder.captured = []
        threading.Thread(target=recorder.serve_forever, daemon=True).start()
        root, backup = Path(tmp), Path(tmp) / "cluster.dump"
        with cluster(root, "A", recorder, args.before) as first:
            first.command("migrate")
            report["before_schema"] = version(first)
            assert version(first) in (27, 28)
            report["postgres"] = first.sql("SHOW server_version;")
            report["vector"] = first.sql("SELECT extversion FROM pg_extension WHERE extname='vector';")
            source = first.sql("SELECT system_identifier FROM pg_control_system();")
            first.chat("关于旧画室，我决定采用杏黄色。", "repl")
            # A binary upgrade may change its static prompt. Compare hashes
            # within a build, including the same client after the restore.
            report["legacy_prefixes"] = first.prefixes
            first = Run(args.after, first.env, first.tmp, first.db, recorder)
            # Never add unattributed chat to the legacy database. Only the
            # original client above may have written before the manual upgrade.
            pre = fingerprint(first)
            count = len(recorder.captured)
            request = {"kind": "chat", "session": "778018c8-ac30-4d44-8e84-2027dfdad235",
                       "input": "关于临时色样，我决定用靛蓝。"}
            frame = json.loads(first.command("desktop-stdio", data=json.dumps(request) + "\n"))
            assert frame["type"] == "error" and "pending_migration" in frame["message"]
            assert len(recorder.captured) == count and fingerprint(first) == pre
            report["before_manual_migration"] = {"schema": version(first), "new_plain_rows": 0,
                                                 "model_requests": 0}
            first.command("migrate")
            first.command("migrate")
            report["after_schema"] = version(first)
            assert version(first) >= 29
            legacy = first.sql("SELECT count(*) FROM sessions WHERE role='user' AND companion_origin IS NULL;")
            report["unassigned_after_migration"] = int(legacy)
            assert int(legacy) >= 1
            assert not json.loads(first.command("continuity","recall","旧画室现在用什么颜色？"))
            report["did_not_adopt_legacy"] = True
            first.chat(["关于星河封面，我决定采用天蓝色。", "以后我说南枝，指的是星河封面。",
                        "下次聊到墨竹装订，提醒我先洗毛笔。", "我第一次去天星剧院，看到一把灰色折扇。"],"repl")
            first.chat("星河封面改成了茶白色。")
            first.chat("关于雾港灯色，我决定用蓝色。")
            first.chat("关于雾港灯色，原决定作废。")
            first.chat("关于古塔顶层，我决定用木纹。")
            first.command("continuity","mute","古塔顶层")
            first.probe("reserve prompt before dump","我们来谈谈墨竹装订。",["先洗毛笔"])
            assert all(x["passed"] for x in first.checks)
            before = digest(first)
            report["before_dump"] = before
            invoke(["pg_dump","-Fc","--no-owner","--no-privileges","--file",str(backup),first.db],
                   first.env, first.tmp)
            report["dump_bytes"] = backup.stat().st_size
        report["first_stopped_before_second_initialized"] = True
        with cluster(root, "B", recorder, args.after) as second:
            target = second.sql("SELECT system_identifier FROM pg_control_system();")
            assert source != target
            report["distinct_cluster_system_identifiers"] = True
            invoke(["pg_restore","--exit-on-error","--no-owner","--no-privileges",
                    "-d",second.db,str(backup)],second.env,second.tmp)
            second.command("migrate")
            after = digest(second)
            assert before == after, (before, after)
            report["after_restore"] = after
            second.probe("alias tracks correction","南枝的颜色如何？",["茶白色"],["天蓝色"])
            second.probe("withdrawal does not revive old value","雾港灯色怎么定的？",["原决定作废"],["蓝色"])
            second.probe("mute survives restore","古塔顶层用什么？",exclude=["木纹"])
            second.probe("open survives cooldown","现在还有哪些事没做完？",["先洗毛笔"])
            second.probe("cooldown preserved","我们接着聊墨竹装订吧。",exclude=["先洗毛笔"])
            second.probe("episodic original still resolves","还记得以前我去天星剧院带了什么吗？",["灰色折扇"])
            second.chat("南枝改成了荷叶绿。")
            second.probe("post-restore alias writes newer canonical choice","星河封面定的什么色？",["荷叶绿"],["茶白色","天蓝色"])
            second.chat("关于墨竹装订，已经做完了。")
            second.probe("post-restore closure","现在还有哪些事没做完？",exclude=["先洗毛笔"])
            assert first.prefixes["desktop"] == second.prefixes["desktop"]
            report["current_prefixes"] = first.prefixes
            report["checks"] = first.checks + second.checks
            assert all(x["passed"] for x in report["checks"]), report["checks"]
            latest = int(second.sql("SELECT max(turn_no) FROM companion_events"))
            assert latest > int(before["companion_turn_order"])
            report["latest_after_new_writes"] = latest
            old = json.loads(second.command("continuity","history","星河封面"))
            assert len(old) == 3 and "荷叶绿" in old[0]["quote"] and "天蓝色" in old[-1]["quote"]
            report["post_restore_history"] = [x["quote"] for x in old]
        recorder.shutdown()
    args.output.write_text(json.dumps(report,ensure_ascii=False,indent=2)+"\n",encoding="utf-8")
    print("OK", len(report["checks"]), "prompt checks", report["postgres"], report["vector"])
    print("schema", report["before_schema"], report["before_manual_migration"], "->", report["after_schema"])
    print("matching SHA-256 per table", report["before_dump"] == report["after_restore"])
    print("post-restore choices", report["post_restore_history"])


if __name__ == "__main__":
    main()
