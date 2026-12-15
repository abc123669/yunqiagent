#!/usr/bin/env python3
"""Exercise real studio entry points across an immediate PostgreSQL restart.

Only fresh disposable databases and an HTTP recorder on 127.0.0.1. The two
synthetic owners give their respective approvals inside the test fixture.
"""
import argparse
import contextlib
import http.server
import json
from pathlib import Path
import signal
import subprocess
import threading

from companion_watch_smoke import (
    blocked, command, event, fingerprint, hold_log, recovered_target, restart, stop, until,
)
from continuity_replay import Capture
from isolated_pg import isolated_pg
from migration_lineage_smoke import database


class Sink(Capture):
    def do_POST(self):
        try:
            super().do_POST()
        except (BrokenPipeError, ConnectionResetError):
            # The second process is deliberately killed with a pending request.
            pass


@contextlib.contextmanager
def recorder():
    received = threading.Event()
    release = threading.Event()

    def withhold():
        received.set()
        assert release.wait(20), "fixture failed to release reply"

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Sink) as server:
        server.reply = json.dumps({
            "title": "晨间蓝鸟", "paragraphs": ["观察蓝色羽毛。"], "based_on": ["purpose"],
            "steps": [{"title": "核对羽色", "done_when": "选出两种羽色"}],
        }, ensure_ascii=False)
        server.captured = []
        server.usage = {"prompt_tokens": 12, "completion_tokens": 17, "total_tokens": 29}
        server.on_request = withhold
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server, received, release
        finally:
            release.set()
            server.shutdown()


def prepare(r, mode, topic, server):
    r.env.update(YQ_LLM_API_KEY="synthetic-local-fixture", YQ_LLM_TIMEOUT_SECS="30",
                 YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                 YQ_LLM_MODEL="recorder-A", TOKIO_WORKER_THREADS="2")
    r.command("migrate")
    path = command(r, "start", topic, "给" + topic + "写一段解说")["id"]
    assert path == 1
    if mode == "prepare":
        seal = command(r, "studio", "preview", path)["confirm"]
        return ["studio", "prepare", str(path), "--confirm", seal]
    series = command(r, "studio", "series", path)["series"]
    assert command(r, "studio", "grant", path, "--confirm", series["confirm"])["max_attempts"] == 1
    return ["watch", "--seconds", "10", "--studio"] if mode == "watch" else ["studio", "tick"]


@contextlib.contextmanager
def launch(r, argv):
    env = dict(r.env, DATABASE_URL=r.env["DATABASE_URL"] + "&application_name=WatchTest")
    p = subprocess.Popen([r.binary, "companion", *argv], env=env, cwd=r.tmp, stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=5)


def draft(r):
    return r.sql("""SELECT p.topic,d.id,d.path_id,d.state,d.tokens,d.payload->>'title'
        FROM companion_drafts d JOIN companion_paths p ON p.id=d.path_id ORDER BY d.id""")


def exercise(cluster, mode):
    # Three simultaneous operations: one kept on its database, one switched,
    # and the replacement's own request interrupted after it reserved #1.
    with recorder() as (server, _, release), contextlib.ExitStack() as stack:
        same = database(cluster, "same_" + mode)
        left = database(cluster, "left_" + mode)
        right = database(cluster, "right_" + mode)
        running = []
        for r, name in ((same, "晨间蓝鸟"), (left, "晨间蓝鸟"), (right, "傍晚红花")):
            args = prepare(r, mode, name, server)
            p = stack.enter_context(launch(r, args))
            count = len(running) + 1
            until(p, lambda: len(server.captured) == count, seconds=5)
            request = server.captured[-1]
            assert json.loads(request["messages"][1]["content"])["topic"] == name
            assert draft(r) == f"{name}|1|1|reserved||"
            running.append(p)
        control, switched, interrupted = running
        interrupted.kill()
        assert interrupted.wait(timeout=5) == -signal.SIGKILL
        rows = fingerprint(right, sequences=False)
        restart(cluster)
        before = recovered_target(right, rows)
        cluster.sql(f"""ALTER DATABASE {left.db} RENAME TO archived_{mode};
                        ALTER DATABASE {right.db} RENAME TO {left.db}""")
        release.set()
        out, err = switched.communicate(timeout=6)
        assert switched.returncode == 1 and "target_changed" in err, (mode, switched.returncode)
        assert left.env["PGPASSWORD"] not in out + err and "晨间蓝鸟" not in out + err
        assert draft(left) == "傍晚红花|1|1|reserved||"
        assert fingerprint(left) == before
        if mode == "watch":
            until(control, lambda: "ready" in draft(same), seconds=5)
            stop(control)
        else:
            control.communicate(timeout=5)
            assert control.returncode == 0
        assert draft(same) == "晨间蓝鸟|1|1|ready|29|晨间蓝鸟"
        if mode != "prepare":
            # Same mock route. No second attempt for either consumed ticket.
            for r in (same, left):
                assert command(r, "studio", "status", 1)[0]["status"] == "spent"
                assert command(r, "studio", "tick") == {"status": "idle"}
        assert len(server.captured) == 3
        event(f"PASS {mode}: same database stores one reply, replacement #1 unchanged, no retries")


def failed_pulse(cluster):
    with recorder() as (server, received, release):
        r = database(cluster, "locked")
        args = prepare(r, "watch", "晨间蓝鸟", server)
        r.env["YQ_DB_STATEMENT_TIMEOUT_SECS"] = "1"
        with contextlib.ExitStack() as stack:
            with hold_log(r):
                p = stack.enter_context(launch(r, args))
                until(p, lambda: blocked(r))
                until(p, lambda: not blocked(r))
                assert not received.wait(.5)
                assert not draft(r)
            assert received.wait(12), "no retry after the failed pulse"
            release.set()
            until(p, lambda: "ready" in draft(r))
            stop(p)
            assert len(server.captured) == 1
            event("PASS watch: blocked pulse times out without spending a ticket; next successful pulse spends once")


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    args = parser.parse_args()
    with isolated_pg(args.binary.resolve(strict=True)) as cluster:
        for mode in ("prepare", "tick", "watch"):
            exercise(cluster, mode)
        failed_pulse(cluster)
    event("PASS studio loopback cluster stopped and removed")


if __name__ == "__main__":
    main()
