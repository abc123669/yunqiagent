"""Offline QQ wire smoke test. Use --real for the optional local rc2_lab model. Requires websockets 14+, createdb, psql,
PGHOST=127.0.0.1, PGPORT, PGUSER and PGPASSWORD for a disposable cluster.
Creates a new hc3_qq_* database. It never connects to a QQ service.
Usage: python scripts/rc3_onebot.py path/to/yunqiagent.exe
"""
import asyncio
import json
import os
import secrets
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote

from websockets.asyncio.server import serve

REQUESTS = []
REAL = "--real" in sys.argv[2:]
if REAL:
    from rc2_lab import infer, MODEL


class Fixture(BaseHTTPRequestHandler):
    """Wire-level probe only. It measures the actual input to the LLM."""
    def log_message(self, *args):
        pass

    def respond(self, content, kind="application/json"):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)

    def do_GET(self):
        self.respond(b'{"data":[{"id":"wire","context_length":32768}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        REQUESTS.append(json.dumps(request["messages"], ensure_ascii=False))
        if REAL:
            message, metrics = infer(request, MODEL)
            reason = "tool_calls" if message.get("tool_calls") else metrics.get("done_reason", "stop")
            result = {"index": 0, "message": message, "finish_reason": reason}
            print("model", MODEL, message, metrics, flush=True)
            print("reference injected", "引用或转发" in REQUESTS[-1], flush=True)
            self.respond(json.dumps({"choices": [result]}).encode())
            return
        output = 'test-Q734 参考值 1.75 GB，等你确认。' if len(REQUESTS) == 1 else '代码 {"ok":null}'
        if request.get("stream"):
            frames = []
            for text in (None, output[:3], output[3:]):
                frames.append({"index": 0, "delta": {"content": text}, "finish_reason": None})
            frames.append({"index": 0, "delta": {}, "finish_reason": "stop"})
            wire = "".join("data: " + json.dumps({"choices": [c]}) + "\n\n" for c in frames)
            self.respond((wire + "data: [DONE]\n\n").encode(), "text/event-stream")
        else:
            message = {"role": "assistant", "content": output}
            result = {"index": 0, "message": message, "finish_reason": "stop"}
            self.respond(json.dumps({"choices": [result]}).encode())


async def exchange(ws, seq, body, extra=(), sender=11, group=None, reject=False):
    parts = [*extra, {"type": "text", "data": {"text": None}},
             {"type": "text", "data": {"text": body}}]
    if group:
        parts.insert(0, {"type": "at", "data": {"qq": "7"}})
    event = dict(post_type="message", message_type="group" if group else "private",
                 message_id=seq, self_id=7, user_id=sender, group_id=group,
                 message=parts, raw_message=("[不支持的元素类型]" if extra else "") + body)
    await ws.send(json.dumps(event))
    actions = []
    replies = []
    while True:
        try:
            timeout = .8 if replies else (160 if REAL else 18)
            action = json.loads(await asyncio.wait_for(ws.recv(), timeout))
        except asyncio.TimeoutError:
            if not replies:
                raise
            return "\n".join(replies), actions
        method, params = action["action"], action["params"]
        actions.append(method)
        if method == "get_msg":
            number = params["message_id"]
            data = {"message_id": number, "message_type": "private",
                    "message": "回读-D743", "sender": {"user_id": 11}}
        elif method == "get_forward_msg":
            data = {"messages": [{"content": "转发-C621"}]}
        else:
            assert method == ("send_group_msg" if group else "send_private_msg")
            assert params.get("group_id" if group else "user_id") == (group or sender)
            assert REAL or params["auto_escape"] is True
            assert REAL or not params["message"].startswith("null")
            data = {"message_id": 1000 + seq + 10000 * len(replies)}
        await ws.send(json.dumps(dict(status="failed" if reject else "ok", data=data, echo=action.get("echo"))))
        if method.startswith("send_"):
            replies.append(params["message"])
            if not REAL:
                await asyncio.sleep(.30)
                return params["message"], actions


async def suite(binary, env, tmp):
    received = asyncio.Queue()

    async def accept(ws):
        await received.put(ws)
        await ws.wait_closed()

    async with serve(accept, "127.0.0.1", 0) as server:
        endpoint = "ws://127.0.0.1:" + str(server.sockets[0].getsockname()[1])
        for phase in range(2):
            proc = subprocess.Popen([binary, "serve", "--mode", "forward", "--endpoint", endpoint,
                                     "--heartbeat", "0m"], env=env, cwd=tmp,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                ws = await asyncio.wait_for(received.get(), 15)
                if REAL:
                    if not phase:
                        lines = [("我在做两批木刻，第一批用榉木，第二批只用枫木。你能提个先做哪批的建议吗？先别动手。", [])]
                    else:
                        lines = [
                            ("就按这个。能复述一下刚才的建议和两批材料吗？", [{"type": "reply", "data": {"id": "1001"}}]),
                            ("还有个小事，帮我在待办清单里记一条：周日核对木刻的编号。", []),
                            ("刚才那条待办记好了吗？", []),
                        ]
                    for i, (line, refs) in enumerate(lines):
                        print("user", phase, line, "reference" if refs else "", flush=True)
                        answer, _ = await exchange(ws, phase * 10 + i + 1, line, refs)
                        print("QQ", answer, flush=True)
                    continue
                if not phase:
                    for user, group in [(99, None),(99,555),(11,556)]:
                        await ws.send(json.dumps(dict(post_type="message",message_id=43,
                            message_type="group" if group else "private",self_id=7,user_id=user,
                            group_id=group,raw_message="/help")))
                    await asyncio.sleep(.15)
                    body, _ = await exchange(ws, 1, "记录试验参数")
                    assert "test-Q734" in body, body
                    continue
                quote_first = [{"type": "reply", "data": {"id": "1001"}}]
                body, actions = await exchange(ws, 2, "这个。", quote_first)
                assert '代码 {"ok":null}' in body, body
                assert "get_msg" not in actions, actions
                assert "test-Q734" in REQUESTS[-1] and "引用或转发" in REQUESTS[-1]
                extra = [{"type": "reply", "data": {"id": "899"}},
                         {"type": "image", "data": {"url": "https://invalid/never-fetch"}},
                         {"type": "forward", "data": {"id": "forward-sample"}}]
                _, actions = await exchange(ws, 3, "比较", extra)
                assert actions[:2] == ["get_msg", "get_forward_msg"], actions
                assert all(x in REQUESTS[-1] for x in ["回读-D743", "转发-C621", "图片"])
                assert "never-fetch" not in REQUESTS[-1]
                requests_before = len(REQUESTS)
                body, _ = await exchange(ws, 4, "这个", quote_first, sender=12)
                assert "没能读全" in body and len(REQUESTS) == requests_before
                await exchange(ws, 5, "群内数据-A821", group=555)
                assert "test-Q734" not in REQUESTS[-1]
                await exchange(ws, 6, "群聊另一人", sender=12, group=555, reject=True)
                assert "群内数据-A821" not in REQUESTS[-1]
                await exchange(ws, 7, "/忘记 test-Q734")
                body, actions = await exchange(ws, 8, "这个", quote_first)
                assert "没能读全" in body and "get_msg" not in actions
                await ws.send(json.dumps(dict(post_type="message", message_type="private",
                    message_id=9, self_id=7, user_id=11, raw_message="我想问的是")))
                await asyncio.sleep(.10)
                await exchange(ws, 10, "昨天的测试。")
                assert "我想问的是" in REQUESTS[-1] and "昨天的测试。" in REQUESTS[-1]
                await ws.close()
                ws=await asyncio.wait_for(received.get(),10)
                body,_=await exchange(ws,11,"/help")
                assert "/usage" in body and "/stop" in body
            finally:
                proc.terminate()
                proc.wait(timeout=10)


def main():
    host = os.environ["PGHOST"]
    if host != "127.0.0.1" or not os.environ["PGPORT"].isdigit():
        raise SystemExit("Only a disposable cluster on 127.0.0.1 is supported")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    name = "hc3_qq_" + secrets.token_hex(5)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as model:
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("YQ_", "YUNQI_", "OPENAI_"))}
        env.update(HOME=tmp, YQ_LLM_API_KEY="offline", YQ_LLM_MODEL="wire",
                   YQ_ONEBOT_ALLOW_USERS="11,12",YQ_ONEBOT_ALLOW_GROUPS="555",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{model.server_port}/v1",
                   NO_PROXY="127.0.0.1,localhost", PGCLIENTENCODING="UTF8")
        subprocess.run(["createdb", "-h", host, "-p", env["PGPORT"], name], check=True, env=env)
        user = quote(env["PGUSER"], safe="")
        password = quote(env["PGPASSWORD"], safe="")
        env.update(PGDATABASE=name, DATABASE_URL=f"postgresql://{user}:{password}@{host}:{env['PGPORT']}/{name}")
        print("Isolated database", name)
        subprocess.run([binary, "migrate"], cwd=tmp, env=env, check=True, stdout=subprocess.DEVNULL)
        if REAL:
            env.update(YQ_LLM_MODEL=MODEL, YQ_LLM_TIMEOUT_SECS="140", YQ_LLM_MAX_TOKENS="320")
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            asyncio.run(suite(binary, env, tmp))
            if REAL:
                print("LLM requests", len(REQUESTS), flush=True)
                return
            result = subprocess.check_output(["psql", "-XAt", "-c",
                "select count(*) from sessions where role='qq_pending'"], env=env).strip()
            assert result == b"1", result
            print("PASS: indexed reply after restart, remote reply, forwarded nodes, image boundary, "
                  "null transport, private/group isolation, negative receipt, erasure, fragments, allowlist and reconnect")
        finally:
            model.shutdown()


if __name__ == "__main__":
    main()
