#!/usr/bin/env python3
"""One paid-or-local studio request per selected synthetic case, never a benchmark.

Supply a loopback OpenAI-compatible test server or an independently managed
restricted proxy (YQ_STUDIO_TEST_PORT; optional disposable local ticket in
YQ_STUDIO_TEST_TICKET). Do not pass a provider secret. No real user input or
database URL is accepted. Requires a disposable PostgreSQL + pgvector cluster.
"""
import argparse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import threading
import time

from continuity_replay import fixture


CASES = {
    "shadow": ("影子日记", "写一张给初学者的观察卡，用两张照片比较一天中影子的方向和长度，提醒不要直视太阳。"),
    "hint": ("小小练习册", "给直角边为6和8的直角三角形求斜边这道题写两层提示，不要提前给出斜边的数值。"),
    "invitation": ("秋叶读书会", "写一段不超过80字的读书会邀请。时间和地点都没定，不要猜，末尾问对方周末是否方便。"),
}


class Relay(BaseHTTPRequestHandler):
    """Meter one request and pass through its response unchanged. No retries."""

    def log_message(self, *args):
        pass

    def do_POST(self):
        s = self.server
        s.calls += 1
        if self.path != "/v1/chat/completions" or s.calls != 1:
            self.send_error(403)
            return
        size = int(self.headers["Content-Length"])
        if size > 20000:
            self.send_error(413)
            return
        body = self.rfile.read(size)
        data = json.loads(body)
        messages = data["messages"]
        if not (
            data["model"] == s.model and not data.get("stream") and not data.get("tools")
            and 0 < data["max_tokens"] <= 1800
            and [x["role"] for x in messages] == ["system", "user"]
            and json.loads(messages[1]["content"]) == s.projection
        ):
            self.send_error(403)
            return
        http = HTTPConnection("127.0.0.1", s.port, timeout=70)
        try:
            headers = {"Content-Type": "application/json"}
            if s.ticket:
                headers["Authorization"] = "Bearer " + s.ticket
            http.request("POST", self.path, body, headers)
            res = http.getresponse()
            raw = res.read(2_000_001)
            s.status = res.status
            if len(raw) > 2_000_000:
                self.send_error(502)
                return
            if res.status == 200:
                usage = json.loads(raw).get("usage") or {}
                s.usage = {k: usage[k] for k in ("prompt_tokens", "completion_tokens", "total_tokens")
                           if isinstance(usage.get(k), int)}
            self.send_response(res.status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except (OSError, ValueError):
            self.send_error(502)
        finally:
            http.close()


def run_case(args, name, ticket):
    topic, purpose = CASES[name]
    with fixture(args.binary) as run, HTTPServer(("127.0.0.1", 0), Relay) as relay:
        relay.status, relay.usage, relay.calls = None, {}, 0
        relay.model, relay.port, relay.ticket = args.model, args.port, ticket
        relay.projection = {"topic": topic, "purpose": purpose}
        thread = threading.Thread(target=relay.serve_forever, daemon=True)
        thread.start()
        run.env.update(YQ_LLM_BASE_URL=f"http://127.0.0.1:{relay.server_port}/v1",
                       YQ_LLM_TIMEOUT_SECS="75")

        def c(*args_):
            return json.loads(run.command("companion", "--json", *map(str, args_), model=args.model))

        try:
            path = c("start", topic, purpose)["id"]
            preview = c("studio", "series", path)["series"]
            assert preview["items"] == [{"step_id": None, "input": relay.projection}]
            c("studio", "grant", path, "--confirm", preview["confirm"])
            started = time.monotonic()
            draft = None
            try:
                tick = c("studio", "tick")
            except RuntimeError:
                assert run.sql("SELECT state FROM companion_drafts") == "failed"
            else:
                draft = c("studio", "show", tick["id"])["payload"]
            elapsed = round(time.monotonic() - started, 2)
            state = run.sql("SELECT state FROM companion_drafts")
            assert state == ("ready" if draft else "failed")
            assert run.sql("SELECT count(*) FROM companion_steps") == "0"
            assert c("studio", "tick") == {"status": "idle"}
            assert relay.calls == 1
            print(json.dumps(dict(case=name, model=args.model, calls=relay.calls,
                                  http=relay.status, usage=relay.usage, seconds=elapsed,
                                  state=state, adopted=0, repeat="idle", payload=draft),
                             ensure_ascii=False), flush=True)
            if relay.status != 200:
                raise SystemExit("Transport failed. Stopping without a retry.")
        finally:
            relay.shutdown()
            thread.join()


def main():
    if not __debug__:
        raise RuntimeError("Do not use -O; checks must be enabled.")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    p.add_argument("--model", required=True)
    p.add_argument("--port", type=int, default=os.getenv("YQ_STUDIO_TEST_PORT"))
    p.add_argument("--case", action="append", choices=CASES, required=True)
    args = p.parse_args()
    if not args.port or not 0 < args.port < 65536 or len(args.case) != len(set(args.case)):
        p.error("Choose a loopback port and each sample at most once.")
    ticket = os.environ.pop("YQ_STUDIO_TEST_TICKET", "")
    for name in args.case:
        run_case(args, name, ticket)


if __name__ == "__main__":
    main()
