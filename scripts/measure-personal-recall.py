#!/usr/bin/env python3
"""Exercise indexed recall at the real CLI boundary. Synthetic fixtures only; no model."""
import argparse
from contextlib import closing
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import threading
import time


def run(binary, count):
    with tempfile.TemporaryDirectory(prefix="yq-recall-") as directory:
        db = Path(directory) / "private.sqlite"
        fixture = {"A": "BRONZE-217", "B": "PAPER-640"}
        posts = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                posts.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                body = (b'data: {"choices":[{"index":0,"delta":{"content":"fixture"}}]}\n\n'
                        b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
                        b'data: [DONE]\n\n')
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()

            def cli(owner, *args):
                env = {key: os.environ[key] for key in ("SystemRoot", "WINDIR") if key in os.environ}
                env.update({"HOME": directory, "USERPROFILE": directory, "PATH": os.environ["PATH"],
                       "YQ_LLM_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
                       "YQ_LLM_MODEL": "fixture", "YQ_LLM_API_KEY": "local-fixture",
                       "NO_PROXY": "127.0.0.1"})
                subprocess.run([binary, "--db", db, "--profile", owner, *args],
                               timeout=15, env=env, check=True, stdout=subprocess.DEVNULL)

            for owner, value in fixture.items():
                cli(owner, "mem", "add", "岚桥的借阅凭条是 " + value)
            for i in range(count):
                cli(("A", "B")[i % 2], "mem", "add", f"归档索引 {i}，常规维护完成")
            timings = []
            for n, (owner, query, expected) in enumerate([
                ("A", "岚桥", [fixture["A"]]), ("B", "岚桥", [fixture["B"]]),
                ("B", "锡箔", []), ("A", "锡箔", [])]):
                before = time.monotonic()
                cli(owner, "chat", "--session", f"fresh-{n}", query)
                timings.append(round((time.monotonic() - before)*1000, 2))
                if len(posts) != n + 1:
                    raise ValueError("unexpected model call count")
                context = json.dumps(posts[n]["messages"], ensure_ascii=False)
                actual = [value for value in fixture.values() if value in context]
                if actual != expected:
                    raise ValueError(f"context mismatch in case {n}")
            server.shutdown()
            thread.join()
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            stored = conn.execute("SELECT count(*) FROM memory").fetchone()[0]
            if stored != count + len(fixture):
                raise ValueError("fixture count mismatch")
        return {"persisted_memories": stored, "filler": count, "profiles": 2,
                "observed_requests": len(posts), "two_char_recall": "2/2",
                "missing_query_controls": "2/2", "cross_profile_markers": 0,
                "process_start_to_mock_reply_ms": timings,
                "root_database_bytes_after_clean_close": db.stat().st_size}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--filler", type=int, default=2000, choices=range(0, 10001), metavar="0..10000")
    args = parser.parse_args()
    print(json.dumps(run(args.binary.resolve(), args.filler), indent=2))
