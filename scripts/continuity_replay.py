#!/usr/bin/env python3
"""Compare real CLI requests on fresh temporary PostgreSQL databases.

Uses only the Python standard library, psql/createdb/dropdb and the supplied CLI
binaries. Set PGUSER/PGPORT/PGPASSWORD for a disposable loopback PG + pgvector.
No remote model or QQ account: the HTTP endpoint records requests and returns a
constant. Measures available evidence, never answer accuracy or delivery.
"""
import argparse
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import uuid
from urllib.parse import quote


class Capture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions", self.path
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.captured.append(request)
        if hook := getattr(self.server, "on_request", None):
            hook()
        reply = {"role": "assistant", "content": getattr(self.server, "reply", "好。")}
        if request.get("stream"):
            frame = {"choices": [{"delta": reply, "finish_reason": "stop"}]}
            body = f"data: {json.dumps(frame)}\n\ndata: [DONE]\n\n".encode()
            kind = "text/event-stream"
        else:
            frame = {"choices": [{"message": reply, "finish_reason": "stop"}]}
            if usage := getattr(self.server, "usage", None):
                frame["usage"] = usage
            body = json.dumps(frame).encode()
            kind = "application/json"
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def invoke(command, env, cwd, data=""):
    p = subprocess.run(command, env=env, cwd=cwd, input=data, text=True,
                       capture_output=True, timeout=90)
    if p.returncode:
        raise RuntimeError(f"{command[:2]}: {p.returncode} {p.stderr[-2000:]}")
    return p.stdout


@contextlib.contextmanager
def fixture(binary):
    # Never point at a user database. A random name is dropped only if this
    # process successfully created it. Cleared environment, fresh HOME, no .env.
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), Capture) as server:
        server.captured = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        db = "yq_replay_" + uuid.uuid4().hex
        user = os.environ.get("PGUSER", "postgres")
        pw = os.environ.get("PGPASSWORD", "")
        port = int(os.environ.get("PGPORT", "5432"))
        account = quote(user, safe="") + (":" + quote(pw, safe="") if pw else "")
        env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH", "SystemRoot")
               if k in os.environ}
        env.update(HOME=tmp, USERPROFILE=tmp, PGHOST="127.0.0.1", PGPORT=str(port),
                   PGUSER=user, PGPASSWORD=pw, RUST_LOG="error", YQ_USAGE_ENABLED="0",
                   DATABASE_URL=f"postgres://{account}@127.0.0.1:{port}/{db}",
                   YQ_LLM_API_KEY="synthetic-local-fixture", YQ_LLM_TIMEOUT_SECS="5",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                   YQ_LLM_MODEL="recorder-A", YQ_LIFE_ENABLED="0")
        invoke(["createdb", db], env, tmp)
        try:
            f = Run(binary, env, tmp, db, server)
            f.command("migrate")
            yield f
        finally:
            server.shutdown()
            invoke(["dropdb", db], env, tmp)


class Run:
    def __init__(self, binary, env, tmp, db, server):
        self.binary = str(Path(binary).resolve())
        self.env, self.tmp, self.db, self.server = env, tmp, db, server
        self.checks = []
        self.prefixes = {}
        self.quotes = []
        self.direct = []
        self.recovery = []
        self.probes = []
        self.largest_evidence = 0

    def sql(self, sql):
        return invoke(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", self.db],
                      self.env, self.tmp, sql).strip()

    def command(self, *args, data="", model="recorder-A"):
        return invoke([self.binary, *args], dict(self.env, YQ_LLM_MODEL=model),
                      self.tmp, data)

    def chat(self, text, surface="desktop"):
        start = len(self.server.captured)
        if surface == "repl":
            items = text if isinstance(text, list) else [text]
            out = self.command("repl", data="\n\n".join(items) + "\n\nquit\n")
            count = len(items)
        else:
            data = {"kind": "chat", "input": text, "session": str(uuid.uuid4())}
            out = self.command("desktop-stdio", model="recorder-B",
                               data=json.dumps(data) + "\n")
            assert '"type":"done"' in out, out[-1600:]
            count = 1
        reqs = self.server.captured[start:]
        assert len(reqs) == count, (len(reqs), count, out[-1600:])
        for req in reqs:
            msgs = req["messages"]
            prefix = hashlib.sha256(msgs[0]["content"].encode()).hexdigest()
            assert self.prefixes.setdefault(surface, prefix) == prefix
            for m in msgs:
                if m["content"].startswith("【相伴时间线"):
                    assert m["role"] == "user"
                    assert len(m["content"]) <= 1400
                    self.largest_evidence = max(self.largest_evidence, len(m["content"]))
        return reqs[-1]

    def probe(self, name, query, include=(), exclude=(), surface="desktop", group="support"):
        req = self.chat(query, surface)
        msgs = req["messages"][1:]
        current = [m for m in msgs if m["role"] == "user" and m["content"] == query]
        assert len(current) == 1, (name, current)
        # Inspect ALL dynamic context, not just our new retrieval layer. A bad
        # value in a legacy summary, greeting or old tool counts as a leak.
        evidence = "\n".join(m["content"] for m in msgs if m is not current[0])
        missing = [x for x in include if x not in evidence]
        leaked = [x for x in exclude if x in evidence]
        self.checks.append(dict(case=name, surface=surface, group=group,
                                passed=not missing and not leaked, missing=missing,
                                leaked=leaked, query=query,
                                expected=list(include), forbidden=list(exclude)))
        self.probes.append(dict(case=name, messages=req["messages"], group=group,
                                expected=list(include), forbidden=list(exclude)))
        self.quotes.extend(dict(case=name, role=m["role"], data=m["content"])
                           for m in msgs if m["content"].startswith("【相伴时间线"))

    def inspect(self, surface, prompt, expected, forbidden=()):
        requests = len(self.server.captured)
        sessions = self.sql("SELECT count(*) FROM sessions;")
        if surface == "repl":
            data = self.command("repl",data=prompt + "\n\nquit\n")
        else:
            request = dict(kind="chat", input=prompt, session=str(uuid.uuid4()))
            rows = self.command("desktop-stdio", data=json.dumps(request) + "\n")
            final = json.loads(rows.strip().splitlines()[-1])
            assert final["type"] == "done" and final["tools"] == 0, final
            data = final["text"]
        assert all(x in data for x in expected), (prompt, data)
        assert not any(x in data for x in forbidden), (prompt, data)
        assert len(self.server.captured) == requests
        assert self.sql("SELECT count(*) FROM sessions;") == sessions
        self.direct.append(dict(surface=surface,query=prompt,expected=list(expected),
                                forbidden=list(forbidden),provider_requests=0,session_writes=0))

    def check_fallback(self):
        # Trigger a failure on the SECOND event only. The first event and
        # its head must roll back, not the successful conversation.
        self.sql("""ALTER TABLE companion_events ADD CONSTRAINT test_reject
                    CHECK (topic <> '迟月计划') NOT VALID;""")
        text = "晴雪计划采用宣纸，迟月计划采用白绸。"
        count = self.sql("SELECT count(*) FROM sessions")
        self.chat(text)
        assert int(self.sql("SELECT count(*) FROM sessions")) == int(count)+2
        assert self.sql("SELECT count(*) FROM sessions WHERE content='" + text + "'") == "1"
        assert self.sql("SELECT count(*) FROM companion_events WHERE topic IN ('晴雪计划','迟月计划')") == "0"
        self.sql("ALTER TABLE companion_events DROP CONSTRAINT test_reject;")
        self.recovery.append("failed second event rolls back entire batch but keeps both session rows")
        self.chat(text)
        assert self.sql("SELECT count(*) FROM companion_events WHERE topic IN ('晴雪计划','迟月计划')") == "2"
        self.recovery.append("subsequent batch succeeds")
        self.env["YQ_CONTINUITY"] = "off"
        self.inspect("desktop", "/回忆 晴雪计划", ["未启用"], ["宣纸"])
        self.chat("晴雪计划改成了胶版纸。")
        req = self.chat("晴雪计划现在用什么纸？")
        assert not any(m["content"].startswith("【相伴时间线") for m in req["messages"])
        assert self.sql("SELECT count(*) FROM companion_events WHERE topic='晴雪计划'") == "1"
        self.recovery.append("kill switch disables automatic reads and writes")
        del self.env["YQ_CONTINUITY"]
        # A legacy REPL archive can predate authenticated ownership metadata.
        # Neither its sampled summary nor its last unassigned turn is evidence.
        sid = str(uuid.uuid4())
        self.sql(f"""
            UPDATE memories SET created_at=now()-interval '365 days' WHERE kind='session_summary';
            INSERT INTO sessions(session_id,role,content,created_at) VALUES
              ('{sid}','user','旧入口来源不明标记',now()-interval '2 days');
            INSERT INTO memories(kind,scope,content,created_at) VALUES
              ('session_summary','conversation:repl:{sid}','旧入口摘要混写标记',now()-interval '1 day');
        """)
        req = self.chat("你好，今天睡得好吗？", "repl")
        assert not any("旧入口" in m["content"] for m in req["messages"])
        self.recovery.append("pre-migration unassigned REPL rows cannot become a welcome hint")

    def run(self, candidate, noise):
        # Twenty-four turns (48 messages): upstream automatically samples
        # positions 0,9,18,28,37,47. Keep both sampled and unsampled controls.
        turns = [f"茶桌边的日常闲聊第{i}回。" for i in range(24)]
        turns[0] = "关于回廊配色，我决定用灰茶色。"
        turns[4] = "关于松影装帧，我决定采用蝴蝶装。"
        turns[7] = "我第一次去潮汐剧场，口袋里有一张梅红票根。"
        turns[12] = "下次聊到竹简装订，提醒我先给纸边试胶。"
        turns[14] = "关于风铃计划，我决定用紫铜片。"
        turns[17] = "以后我说云桥，指的是回廊配色。"
        self.chat(turns, "repl")
        self.probe("sampled control", "回廊配色选的什么？", ["灰茶色"])
        self.probe("unsampled decision", "松影装帧选了哪种方式？", ["蝴蝶装"])
        self.probe("unsampled episode", "还记得我第一次去潮汐剧场带了什么吗？", ["梅红票根"])
        self.probe("nickname", "云桥最后怎么定的？", ["灰茶色"])
        self.chat("关于回廊配色，改成青竹色。")
        self.probe("correction", "回廊配色最后选的是什么？", ["青竹色"], ["灰茶色"], "repl")
        self.chat("关于回廊配色，如果改成蔷薇红怎么样？")
        self.chat("朋友说：“关于回廊配色，我决定用绯红色。”")
        self.probe("conditional and quoted", "回廊配色还按原方案吗？", ["青竹色"],
                   ["灰茶色", "蔷薇红", "绯红色"])
        if candidate:
            self.inspect("repl","/回忆 云桥",["青竹色","desktop#"],["灰茶色"])
            self.inspect("desktop","/回忆 云桥最初怎么定的",["青竹色","灰茶色","仅作历史","repl#"])
            self.inspect("desktop","/回忆 待办",["给纸边试胶"])
            self.inspect("desktop","/recall 北方候鸟",["没有可核对"])
        self.probe("opportunity", "我们来谈谈竹简装订。", ["给纸边试胶"])
        self.probe("cooldown", "竹简装订换个压法呢？", exclude=["给纸边试胶"], group="quiet")
        self.probe("open despite cooldown", "现在还有哪些事没做完？", ["给纸边试胶"])
        self.chat("关于竹简装订，已经做完了。")
        self.probe("terminal evidence", "竹简装订目前什么状态？", ["已经做完了"], ["给纸边试胶"])
        self.probe("not open", "现在还有哪些事没做完？", exclude=["给纸边试胶"], group="quiet")
        self.chat("关于风铃计划，原决定作废。")
        self.probe("withdrawal", "风铃计划现在还按原决定吗？", ["原决定作废"], ["紫铜片"])
        self.probe("not topical", "不想聊回廊配色，今天听点音乐吧。",
                   exclude=["灰茶色","青竹色","梅红票根","紫铜片"], group="quiet")
        self.probe("abstain on unrelated", "还记得我参加跳水比赛的事情吗？",
                   exclude=["灰茶色","青竹色","梅红票根","紫铜片"], group="quiet")
        if candidate:
            missed = self.probes[-1]["messages"]
            assert any(m["role"]=="system" and "本轮没有匹配的时间线原话" in m["content"]
                       for m in missed), "uncertainty signal missing"
            assert not any("本轮没有匹配的时间线原话" in m["content"]
                           for m in self.probes[2]["messages"]), "known episode marked unknown"
        # Synthetic aging, not wall-clock endurance. Shift dates *in this
        # throwaway database only*, then add the same ordinary memories.
        self.sql("""
            UPDATE sessions SET created_at=created_at-interval '25 years';
            UPDATE memories SET created_at=created_at-interval '25 years',
                updated_at=updated_at-interval '25 years';
        """)
        if candidate:
            self.sql("UPDATE companion_events SET noticed_at=noticed_at-interval '25 years';")
        self.sql(f"""
            INSERT INTO memories(kind,content)
            SELECT 'env','铁道档案第'||i||'页，校样待整理。'
            FROM generate_series(1,{noise}) i;
            ANALYZE memories;
        """)
        self.probe("cold decision", "松影装帧后来怎么定的？", ["蝴蝶装"])
        self.probe("cold episode", "还记得以前我在潮汐剧场的事情吗？", ["梅红票根"])
        self.probe("cold alias follows revision", "云桥的颜色如何？", ["青竹色"], ["灰茶色"])
        self.probe("cold closed", "竹简装订还需要我做什么？", ["已经做完了"], ["给纸边试胶"])
        self.probe("cold retract", "风铃计划选的是什么？", ["原决定作废"], ["紫铜片"])
        self.probe("cold unrelated", "我想去新的面包店。",
                   exclude=["青竹色","梅红票根","紫铜片","蝴蝶装"], group="quiet")
        if candidate:
            self.command("continuity", "mute", "回廊配色")
            self.probe("mute by alias", "云桥的颜色如何？", exclude=["青竹色"], group="control")
            self.command("continuity", "unmute", "回廊配色")
            self.probe("unmute", "云桥怎么定的？", ["青竹色"], group="control")
            past = json.loads(self.command("continuity", "history", "回廊配色"))
            assert [r["state"] for r in past] == ["decided","decided"], past
            at = json.loads(self.command("continuity","history","回廊配色","--at",past[-1]["noticed_at"]))
            assert len(at)==1 and "灰茶色" in at[0]["quote"], at
            self.chat("关于回廊配色，改成秋香色。")
            self.probe("live after simulated years", "云桥最新是什么颜色？",
                       ["秋香色"], ["灰茶色", "青竹色"], group="control")
            self.sql("INSERT INTO memories(kind,scope,content) VALUES ('user','conversation:group:911','群聊隔离标记');")
            self.probe("group memory isolation","群聊隔离标记能找到吗？",
                       exclude=["群聊隔离标记"],group="control")
            self.check_fallback()
        scores = {}
        for group in sorted(set(x["group"] for x in self.checks)):
            checks = [x for x in self.checks if x["group"]==group]
            scores[group] = [sum(x["passed"] for x in checks),len(checks)]
        return dict(scores=scores, requests=len(self.server.captured),
                    model_labels=sorted(set(r["model"] for r in self.server.captured)),
                    prefix_per_surface=self.prefixes, max_evidence_chars=self.largest_evidence,
                    checks=self.checks, timeline_frames=self.quotes, direct=self.direct,
                    recovery=self.recovery)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, help="unmodified upstream yunqiagent")
    parser.add_argument("--after", type=Path, default=Path("target/debug/yunqiagent"))
    parser.add_argument("--noise", type=int, default=1200)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--capture", type=Path, help="save synthetic probe messages for offline reader evaluation")
    args = parser.parse_args()
    assert 501 <= args.noise <= 100000
    result = {"simulated_years":25, "noise_memories":args.noise,
              "metric":"presence of required evidence and absence of forbidden fragments in dynamic requests",
              "endpoint":"loopback constant response; no model inference"}
    probes = {}
    for name, binary in (("before",args.before),("after",args.after)):
        if binary is not None:
            with fixture(binary) as run:
                report=run.run(name=="after",args.noise)
                report["binary_sha256"]=hashlib.sha256(binary.read_bytes()).hexdigest()
                result[name]=report
                probes[name]=run.probes
                print(name,report["scores"],"requests",report["requests"],flush=True)
                for row in report["checks"]:
                    if not row["passed"]:
                        print("  FAIL",row["case"],"missing",row["missing"],"leaked",row["leaked"])
    if args.capture:
        args.capture.write_text(json.dumps(probes,ensure_ascii=False),encoding="utf-8")
    if args.output:
        args.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+"\n",encoding="utf-8")
    if "before" in result:
        assert result["before"]["prefix_per_surface"]==result["after"]["prefix_per_surface"]
    assert all(c["passed"] for c in result["after"]["checks"]), "regression: see cases above"


if __name__ == "__main__":
    main()
