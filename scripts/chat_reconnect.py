#!/usr/bin/env python3
"""Run real chat clients across a private PostgreSQL restart and same-name swap.

Uses only disposable databases from isolated_pg and a loopback HTTP recorder.
No externally supplied DSN, credentials, server paths or model endpoint.
"""
import argparse
import contextlib
import fcntl
import json
import os
import pty
import re
import select
import struct
import subprocess
import termios
import time
import uuid
from pathlib import Path

from companion_studio_reconnect import recorder
from companion_watch_smoke import event, fingerprint, recovered_target, restart, until
from continuity_resume import context
from isolated_pg import isolated_pg
from migration_lineage_smoke import database


def chat_env(r, server):
    return dict(r.env, YQ_LLM_API_KEY="synthetic-local-fixture", YQ_LLM_TIMEOUT_SECS="30",
                YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                YQ_LLM_MODEL="recorder-A", TOKIO_WORKER_THREADS="2")


def swap(cluster, original, replacement):
    rows = fingerprint(replacement, sequences=False)
    restart(cluster)
    before = recovered_target(replacement, rows)
    cluster.sql(f"""ALTER DATABASE {original.db} RENAME TO archived_{original.db};
                    ALTER DATABASE {replacement.db} RENAME TO {original.db}""")
    return before


@contextlib.contextmanager
def desktop(r, server, text, sid):
    p = subprocess.Popen([r.binary, "desktop-stdio"], env=chat_env(r, server), cwd=r.tmp,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True)
    try:
        req = {"kind": "chat", "session": sid, "input": text}
        p.stdin.write(json.dumps(req) + "\n")
        p.stdin.close()
        p.stdin = None
        yield p
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=5)


def frames(p, r):
    out, err = p.communicate(timeout=6)
    assert p.returncode == 0 and r.env["PGPASSWORD"] not in out + err
    return [json.loads(line) for line in out.splitlines()]


def desktop_in_flight(cluster, seed):
    # Both calls have already reached the recorder. Only the stable target
    # may archive the reply and emit a successful terminal frame.
    same = database(cluster, "desktop_same", seed.db)
    left = database(cluster, "desktop_left", seed.db)
    right = database(cluster, "desktop_right", seed.db)
    sid = str(uuid.uuid4())
    message = "关于冬日画集，我决定选墨蓝。"
    with recorder() as (server, _, release):
        server.reply = "画集用墨蓝。"
        with desktop(same, server, message, sid) as control, desktop(left, server, message, sid) as moved:
            until(moved, lambda: len(server.captured) == 2, seconds=5)
            assert all(next(m["content"] for m in reversed(req["messages"]) if m["role"] == "user")
                       == message for req in server.captured)
            assert not same.sql("SELECT id FROM sessions") and not left.sql("SELECT id FROM sessions")
            before = swap(cluster, left, right)
            release.set()
            ok = frames(control, same)
            rejected = frames(moved, left)
            assert len(server.captured) == 2
            assert [f["type"] for f in ok if f["type"] in ("done", "error")] == ["done"]
            query = f"SELECT role,content FROM sessions WHERE session_id='{sid}' ORDER BY id"
            assert same.sql(query) == f"user|{message}\nassistant|{server.reply}"
            terminal = [f["type"] for f in rejected if f["type"] in ("done", "error")]
            archived = len(left.sql(query).splitlines())
            assert terminal == ["error"] and archived == 0, (terminal, archived)
            assert "target_changed" in rejected[-1]["message"]
            assert message not in rejected[-1]["message"]
            assert fingerprint(left) == before
            event("PASS desktop in flight: same target saved one pair, replacement unchanged, "
                  "one error instead of done, no second model request")


@contextlib.contextmanager
def console(r, client, server=None):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 132, 0, 0))
    saved = termios.tcgetattr(slave)
    env = dict(chat_env(r, server) if server else r.env, TERM="xterm-256color", LANG="C.UTF-8")
    args = ["companion", "desk"] if client == "desk" else [client]
    p = subprocess.Popen([r.binary, *args], stdin=slave, stdout=slave, stderr=slave,
                         cwd=r.tmp, env=env)

    def read_until(*targets):
        data = b""
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if select.select([master], [], [], .1)[0]:
                data += os.read(master, 131072)
                clean = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z~]", b"", data)
                assert r.env["PGPASSWORD"].encode() not in clean
                if any(t.encode() in clean for t in targets):
                    return clean.decode(errors="replace")
            elif p.poll() is not None:
                break
        raise AssertionError((client, "terminal did not report", targets, p.poll()))

    def send(text):
        payload = text.encode()
        if client != "repl":
            payload = b"\x1b[200~" + payload + b"\x1b[201~"
        os.write(master, payload + b"\r")

    try:
        read_until({"repl": "> ", "tui": "输入", "desk": "有记录"}[client])
        yield p, send, read_until
        assert p.wait(timeout=3) == 1
        assert termios.tcgetattr(slave) == saved, "terminal was left in raw mode"
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=3)
        os.close(master)
        os.close(slave)


def between_turns(cluster, seed, client):
    # The old session and new database describe different projects. A mixed
    # prompt would expose one owner's conversation to the other's context.
    original = database(cluster, client + "_active", seed.db)
    replacement = database(cluster, client + "_other", seed.db)
    with recorder() as (server, _, release):
        release.set()
        replacement.command("mem", "add", "user", "日出画集还有一项：核对云杉灰。")
        with console(original, client, server) as (p, send, read):
            server.reply = "首轮聊天完成。"
            send("请把雨林红写进今晚的短诗。")
            read(server.reply)
            until(p, lambda: original.sql("SELECT count(*) FROM sessions") == "2", seconds=4)
            restart(cluster)
            server.reply = "原会话已续上。"
            send("接着上句，再来一句。")
            read(server.reply)
            until(p, lambda: original.sql("SELECT count(*) FROM sessions") == "4", seconds=4)
            assert len(server.captured) == 2 and "雨林红" in context(server.captured[-1])
            assert original.sql("SELECT count(DISTINCT session_id) FROM sessions") == "1"
            before = swap(cluster, original, replacement)
            server.reply = "意外发送了第三轮。"
            send("日出画集还有什么没做？")
            output = read("target_changed", server.reply)
            if len(server.captured) != 2:
                mixed = context(server.captured[-1])
                raise AssertionError((client, "requests", len(server.captured), "both contexts",
                                      "云杉灰" in mixed and "雨林红" in mixed,
                                      "replacement session rows", original.sql("SELECT count(*) FROM sessions")))
            assert "target_changed" in output and "云杉灰" not in output
        assert len(server.captured) == 2 and fingerprint(original) == before
        event(f"PASS {client} PTY: same target resumed with history; replacement unchanged, "
              "no third request, exit 1 with terminal settings restored")


def offline_desk(cluster, seed):
    original = database(cluster, "desk_active", seed.db)
    replacement = database(cluster, "desk_other", seed.db)
    with console(original, "desk") as (_, send, read):
        restart(cluster)
        send("/记下 关于离线灯塔，我还要核对潮汐。")
        read("已记下原话")
        assert original.sql("SELECT origin,body FROM companion_notes") == "desk|关于离线灯塔，我还要核对潮汐。"
        before = swap(cluster, original, replacement)
        send("/记下 关于纸帆小队，我还要核对船票。")
        output = read("target_changed", "已记下原话")
        count = original.sql("SELECT count(*) FROM companion_notes")
        assert "target_changed" in output and count == "0", ("replacement notes", count)
    assert fingerprint(original) == before
    event("PASS offline desk PTY: original note saved after restart, replacement unchanged, "
          "terminal settings restored without configuring a model")


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    args = parser.parse_args()
    with isolated_pg(args.binary.resolve(strict=True)) as cluster:
        seed = database(cluster, "seed")
        seed.command("migrate")
        desktop_in_flight(cluster, seed)
        for client in ("repl", "tui"):
            between_turns(cluster, seed, client)
        offline_desk(cluster, seed)
    event("PASS chat loopback cluster stopped and removed")


if __name__ == "__main__":
    main()
