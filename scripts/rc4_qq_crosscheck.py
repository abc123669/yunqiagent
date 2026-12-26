"""Synthetic OneBot -> disposable PostgreSQL -> loopback LLM -> receipt.
Python 3.10+, psycopg 3 and websockets 14+. No real account or provider.
Use --baseline only to collect observations of the unpatched candidate.
"""
import argparse
import asyncio
import json
import os
import secrets
import subprocess
import tempfile
import threading
import uuid
from contextlib import asynccontextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote

import psycopg
from websockets.asyncio.server import serve


class Local(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, obj):
        data = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply({"data": [{"id": "fixture", "context_length": 32768}]})

    def do_POST(self):
        raw = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.seen.append(json.dumps(raw["messages"], ensure_ascii=False))
        if self.server.real:
            from rc2_lab import infer
            msg, metrics = infer(raw,"rafw007/qwen35-claude-coder:4b")
            reason = "tool_calls" if msg.get("tool_calls") else metrics.get("done_reason","stop")
            self.reply({"choices":[{"index":0,"message":msg,"finish_reason":reason}]})
            return
        self.reply({"choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "已读到测试消息。"}}]})


def event(user, mid, text):
    return json.dumps(dict(post_type="message", message_type="private", self_id=7,
                           user_id=user, message_id=mid, raw_message=text))


async def chat(ws, user, mid, body, timeout=12, ok=True, reference=None):
    packet = json.loads(event(user, mid, body))
    if reference:
        packet["message"] = [{"type":"reply","data":{"id":str(reference)}},
                             {"type":"text","data":{"text":body}}]
    await ws.send(json.dumps(packet))
    try:
        response = json.loads(await asyncio.wait_for(ws.recv(), timeout))
    except asyncio.TimeoutError:
        return None
    assert response["action"] == "send_private_msg" and response["params"]["user_id"] == user
    if response.get("echo"):
        await ws.send(json.dumps(dict(status="ok" if ok else "failed", echo=response["echo"],
                                      data={"message_id": mid + 10000}, retcode=0 if ok else 1)))
    await asyncio.sleep(.25)
    return response["params"]["message"]


async def run(binary, env, root, db, provider):
    mappings = {"private:11": str(uuid.uuid4()), "private:22": str(uuid.uuid4()),
                "private:33": str(uuid.uuid4())}
    state = root / "home" / ".yunqiagent"
    state.mkdir(parents=True)
    (state / "sessions.json").write_text(json.dumps(mappings), encoding="utf-8")
    insert = "INSERT INTO sessions(session_id,role,content) VALUES (%s,'user',%s)"
    db.execute(insert, (mappings["private:11"], "ORIGINAL-11"))
    db.execute("INSERT INTO memories(scope,kind,content) VALUES ('conversation:private:11','user','CARD-11')")
    # A local file alone cannot prove that an unbound historical UUID
    # belongs to this caller. Only an independently verified mapping can.
    # Simulate a stale sessions.json restored from a different backup.
    wrong = mappings["private:22"]
    db.execute(insert, (wrong, "OWNER-99"))
    db.execute("INSERT INTO memories(scope,kind,content) VALUES (%s,'user','OWNER-99')",
               ("conversation:onebot:" + wrong,))
    db.execute("INSERT INTO conversation_state(session_id,channel,reminder_key) VALUES (%s,'onebot','private:99')",
               (wrong,))
    todo = json.dumps([dict(text="核对样张序号", status="pending")])
    db.execute("INSERT INTO conversation_state(session_id,channel,reminder_key,todos) VALUES (%s,'onebot','private:33',%s)",
               (mappings["private:33"], todo))
    queue = asyncio.Queue()

    async def peer(ws):
        await queue.put(ws)
        await ws.wait_closed()

    results = {}

    async with serve(peer, "127.0.0.1", 0) as server:
        addr = "ws://127.0.0.1:" + str(server.sockets[0].getsockname()[1])

        @asynccontextmanager
        async def boot(profile_only=False):
            child = env.copy()
            if profile_only:
                child.pop("HOME", None)
            proc = subprocess.Popen([binary, "serve", "--mode", "forward",
                                     "--endpoint", addr, "--heartbeat", "0m"],
                                    cwd=root, env=child, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                yield await asyncio.wait_for(queue.get(), 18)
            finally:
                proc.terminate()
                proc.wait(timeout=10)

        if provider.real:
            # New synthetic case. The model has no access to the fixture answer.
            first = "我爸给我那块老怀表周五别上弦，先看表冠是不是松了。你把我的交代简短说一遍就行。"
            second = "就刚才这件事，我要先看哪里？还有什么不能做？"
            async with boot() as ws:
                reply = await chat(ws,33,101,first,timeout=160)
                print(json.dumps({"input":first,"reply":reply},ensure_ascii=False),flush=True)
            async with boot() as ws:
                follow = await chat(ws,33,102,second,timeout=160,reference=10101)
                print(json.dumps({"input":second,"reply":follow},ensure_ascii=False),flush=True)
            return {"restart_reply":bool(follow),
                    "quote_injected":"引用或转发" in provider.seen[-1],
                    "accepted":db.execute("SELECT count(*) FROM sessions WHERE role='assistant' AND tool_calls->>'delivery'='accepted'").fetchone()[0]==2}
        async with boot() as ws:
            orphan=await chat(ws, 11, 901, "/compress")
            results["unbound_history_blocked"]=bool(orphan) and "ORIGINAL-11" not in orphan
            # Stage the explicit mapping and the scoped memory exactly as the
            # verified two-database import does. Do not modify an existing binding.
            db.execute("INSERT INTO conversation_state(session_id,channel,reminder_key) VALUES (%s,'onebot','private:11') ON CONFLICT DO NOTHING",(mappings["private:11"],))
            db.execute("UPDATE memories SET scope=%s WHERE scope='conversation:private:11'",("conversation:onebot:"+mappings["private:11"],))
            results["legacy_private_memory"] = "CARD-11" in (await chat(ws, 11, 1, "/记忆") or "")
            results["legacy_uuid"] = "ORIGINAL-11" in (await chat(ws, 11, 2, "/compress") or "")
            a = await chat(ws, 22, 3, "/记忆")
            b = await chat(ws, 22, 4, "/compress")
            results["wrong_memory_blocked"] = bool(a) and "OWNER-99" not in a
            results["wrong_summary_blocked"] = bool(b) and "OWNER-99" not in b
            await chat(ws, 22, 5, "WRONG-INPUT-22")
            results["wrong_input_blocked"] = db.execute(
                "SELECT count(*) FROM sessions WHERE session_id=%s AND content='WRONG-INPUT-22'", (wrong,)
            ).fetchone()[0] == 0
            await chat(ws, 22, 6, "/忘记 OWNER-99")
            results["wrong_erasure_blocked"] = db.execute(
                "SELECT count(*) FROM sessions WHERE session_id=%s AND content='OWNER-99'", (wrong,)
            ).fetchone()[0] == 1
            results["proposal"] = "核对样张序号" in (await chat(ws, 33, 7, "先问我确认后把第一项打勾") or "")
            await chat(ws, 11, 8, "旧信封编号")
        async with boot() as ws:
            await chat(ws, 33, 9, "可以")
            results["restart_confirmation"] = db.execute(
                "SELECT todos->0->>'status' FROM conversation_state WHERE session_id=%s", (mappings["private:33"],)
            ).fetchone()[0] == "done"
            # Reconnect redelivery then a fresh same-user fragment in one window.
            await ws.send(event(11, 8, "旧信封编号"))
            await asyncio.sleep(.05)
            answer = await chat(ws, 11, 10, "NEW-FRAGMENT-10", timeout=3)
            results["new_fragment_after_replay"] = bool(answer) and "NEW-FRAGMENT-10" in provider.seen[-1]
            results["old_fragment_once"] = db.execute(
                "SELECT count(*) FROM sessions WHERE session_id=%s AND content LIKE '%%旧信封编号%%'", (mappings["private:11"],)
            ).fetchone()[0] == 1
            await chat(ws, 11, 13, "请保留测试草稿", ok=False)
            results["unaccepted_not_history"] = db.execute(
                "SELECT role FROM sessions WHERE session_id=%s ORDER BY id DESC LIMIT 1", (mappings["private:11"],)
            ).fetchone()[0] == "qq_pending"
        async with boot(profile_only=True) as ws:
            results["profile_only_uuid"] = "ORIGINAL-11" in (await chat(ws, 11, 20, "/compress") or "")
    return results


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", action="store_true")
    parser.add_argument("--real", action="store_true", help="use only the local 4b Ollama model via RC2_OLLAMA_PORT")
    args = parser.parse_args()
    binary = str(args.binary.resolve(strict=True))
    host, port = os.environ["PGHOST"], os.environ["PGPORT"]
    if host != "127.0.0.1" or not port.isdigit():
        raise SystemExit("Disposable PostgreSQL on 127.0.0.1 required")
    database = "hc4_qq_" + secrets.token_hex(6)
    user, password = (quote(os.environ[k], safe="") for k in ("PGUSER", "PGPASSWORD"))
    uri = f"postgresql://{user}:{password}@{host}:{port}/{database}"
    with psycopg.connect(uri.rsplit("/", 1)[0] + "/postgres", autocommit=True) as admin:
        admin.execute("CREATE DATABASE " + database)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Local) as server:
        root = Path(tmp)
        home = str(root / "home")
        server.seen = []
        server.real = args.real
        if args.real:
            if not os.environ.get("RC2_OLLAMA_PORT","").isdigit():
                raise SystemExit("Specify the isolated RC2_OLLAMA_PORT")
            print("local Ollama 4b, simulated OneBot", flush=True)
        env = {k: v for k, v in os.environ.items() if k.upper() in
               {"PATH", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "PATHEXT", "TEMP", "TMP"}}
        env.update(HOME=home, USERPROFILE=home, DATABASE_URL=uri, YQ_ONEBOT_ALLOW_USERS="11,22,33",
                   NO_PROXY="*", YQ_LLM_API_KEY="offline", YQ_LLM_MODEL="fixture",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
        if args.real:
            env.update(YQ_LLM_MODEL="rafw007/qwen35-claude-coder:4b",YQ_LLM_TIMEOUT_SECS="130")
        subprocess.run([binary, "migrate"], check=True, env=env, cwd=tmp,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with psycopg.connect(uri, autocommit=True) as db:
                results = asyncio.run(run(binary, env, root, db, server))
        finally:
            server.shutdown()
    print(json.dumps(dict(db=database, checks=results), ensure_ascii=False, indent=2))
    if not args.baseline and not all(results.values()):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
