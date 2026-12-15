#!/usr/bin/env python3
"""Run real chat clients across a private PostgreSQL restart and same-name swap.

Uses only disposable databases from isolated_pg and a loopback HTTP recorder.
No externally supplied DSN, credentials, server paths or model endpoint.
"""
import argparse
import contextlib
import json
from pathlib import Path
import subprocess
import uuid

from companion_studio_reconnect import recorder
from companion_watch_smoke import event, fingerprint, recovered_target, restart, until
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
    event("PASS chat loopback cluster stopped and removed")


if __name__ == "__main__":
    main()
