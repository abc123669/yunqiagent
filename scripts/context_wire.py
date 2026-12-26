"""Capture compatible requests on loopback using a disposable database, never a real provider."""
import argparse
import json
import os
import secrets
import socket
import subprocess as sp
import tempfile
import threading
import time
import uuid
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import Request
from homecoming_loopback import FakeModel, ThreadingHTTPServer, opener

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("output", type=Path)
parser.add_argument("--stress",action="store_true")
parser.add_argument("--capture",type=Path,help="Save the synthetic request messages for offline replay")
parser.add_argument("--cost",action="store_true")
parser.add_argument("--stories",action="store_true")
parser.add_argument("--holdout",action="store_true")
parser.add_argument("--story-capture",type=Path,help="Write synthetic story requests for offline replay")
args = parser.parse_args()
binary = str(args.binary.resolve(strict=True))
url = os.environ["YQ_TEST_DATABASE_URL"]
db = urlsplit(url)
if db.hostname != "127.0.0.1" or not db.path.startswith("/hc_ctx_"):
    raise SystemExit("Expected a new hc_ctx_ database on loopback")
requests = []
embedding_calls=[]
token = secrets.token_hex(24)


class Capture(FakeModel):
    def send_json(self,code,obj):
        body=json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type","application/json")
        self.send_header("Content-Length",str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send_json(200,{"data":[{"id":"different-deployment","max_model_len":1000},
          {"id":"fixture-wire","context_length":32768,"max_input_tokens":22000,"max_output_tokens":768}]})

    def do_POST(self):
        if self.path=="/embeddings":
            request=json.loads(self.rfile.read(int(self.headers["content-length"])))
            embedding_calls.extend(request["input"])
            time.sleep(.015)
            self.send_json(200,{"data":[{"index":i,"embedding":[1.0]+[0.0]*(request["dimensions"]-1)}
                for i in range(len(request["input"]))]})
            return
        if not self.path.endswith("/chat/completions"):
            self.send_error(404)
            return
        body = self.rfile.read(int(self.headers["content-length"]))
        req = json.loads(body)
        requests.append(req)
        raw = body.decode()
        if args.stress and "工具压力-847" in raw:
            has_result=any(m["role"]=="tool" for m in req["messages"])
            if not has_result:
                args1={"action":"write","items":[{"text":"核对回执","status":"done"}]}
                call={"id":"call_probe","type":"function","function":{"name":"todo","arguments":json.dumps(args1)}}
                self.send_json(200,{"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[call]},"finish_reason":"tool_calls"}]})
            elif not getattr(self.server,"retried",False):
                self.server.retried=True
                self.send_json(400,{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}})
            else:
                self.send_json(200,{"choices":[{"index":0,"message":{"role":"assistant","content":"已核对工具回执"},"finish_reason":"stop"}]})
            return
        # A deliberately narrow evidence reader, used to compare context availability only.
        content = "证据不足，哪件事？"
        if "榉木底座" in raw:
            content = "先用榉木底座。"
        elif "120GB" in raw and "打算放进录音机" in raw:
            content = "只看到准备放进录音机，没看到已经装好的记录。"
        elif "256GB" in raw and "打算放进存储盒" in raw:
            content = "只看到准备放进存储盒，没看到已经装好的记录。"
        data = json.dumps({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type","application/json")
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def common(a,b):
    i = 0
    for left,right in zip(a,b):
        if left!=right:
            break
        i+=1
    return i


def sid(label):
    return str(uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-serve-api:"+label))


with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1",0),Capture) as server:
    env={k:v for k,v in os.environ.items() if not k.upper().startswith(("YQ_","YUNQI_","OPENAI_"))}
    env.update(HOME=tmp,DATABASE_URL=url,YQ_API_TOKEN=token,YQ_LLM_API_KEY="offline",
               YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",YQ_LLM_MODEL="fixture-wire",
               YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="127.0.0.1,localhost",
               PGHOST=db.hostname,PGPORT=str(db.port),PGDATABASE=db.path[1:],PGUSER=db.username,
               PGPASSWORD=db.password,PGCLIENTENCODING="UTF8")
    if args.cost:
        env.update(YQ_EMBEDDING_URL=f"http://127.0.0.1:{server.server_port}/embeddings",YQ_EMBEDDING_MODEL="local-vector",
            YQ_EMBEDDING_VERSION="fixture-v1",YQ_EMBEDDING_SESSION="api:"+sid("benchA"))
    child=dict(cwd=tmp,env=env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
    sp.run([binary,"migrate"],check=True,**child)

    def sql(query):
        return sp.check_output(["psql","-X","-At","-v","ON_ERROR_STOP=1"],input=query.encode(),env=env,cwd=tmp).decode().strip()

    if sql("SELECT (SELECT count(*) FROM sessions)+(SELECT count(*) FROM memories)")!="0":
        raise SystemExit("Use a fresh database")
    for label,color in [("benchA","青灰"),("benchB","米白")]:
        key=sid(label)
        sql(f"""INSERT INTO memories(scope,kind,content,meta)
        VALUES('conversation:api:{key}','user','榉木底座配{color}外壳','{{"verification":"confirmed"}}');
        INSERT INTO sessions(session_id,role,content)
        SELECT '{key}',CASE WHEN n%2=0 THEN 'assistant' ELSE 'user' END,'相同对话片段 '||n FROM generate_series(1,20)n;""")
    for label,amount,plan in [("old","120GB","打算放进录音机"),("other","256GB","打算放进存储盒")]:
        key=sid(label)
        sql(f"""INSERT INTO sessions(session_id,role,content,created_at)
        VALUES ('{key}','user','去年林姐送了我一张{amount}存储卡，我{plan}。',now()-interval '101 days');
        INSERT INTO sessions(session_id,role,content)
        SELECT '{key}',CASE WHEN n%2=0 THEN 'assistant' ELSE 'user' END,'今天的花市 '||n FROM generate_series(1,600)n;
        INSERT INTO sessions(session_id,role,content) VALUES ('{key}','user','还记得林姐之前送的存储卡吗？'),('{key}','assistant','你想确认哪一点？');""")
    cases=[]
    if args.stories or args.holdout:
        cases=json.loads(Path(__file__).with_name("context_holdout.json" if args.holdout else "context_stories.json").read_text(encoding="utf8"))
        def literal(text):
            return "'"+text.replace("'","''")+"'"
        for case in cases:
            session=sid("story-"+case["id"])
            original=",".join(f"('{session}','user',{literal(line)},now()-interval '105 days'+interval '{idx} minute')" for idx,line in enumerate(case["old"]))
            sql(f"""INSERT INTO sessions(session_id,role,content,created_at) VALUES {original};
            INSERT INTO sessions(session_id,role,content)
              SELECT '{session}',CASE WHEN n%2=0 THEN 'assistant' ELSE 'user' END,'山路见闻 '||n FROM generate_series(1,730)n;
            INSERT INTO sessions(session_id,role,content) VALUES('{session}','user',{literal(case["hint"])});""")
    if args.stress:
        sql(f"""INSERT INTO sessions(session_id,role,content)
          SELECT '{sid("loop")}',CASE WHEN n%2=0 THEN 'assistant' ELSE 'user' END,'会前交流 '||n FROM generate_series(1,18)n;""")
    threading.Thread(target=server.serve_forever,daemon=True).start()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        addr="127.0.0.1:"+str(sock.getsockname()[1])
    proc=sp.Popen([binary,"serve-api","--bind",addr],**child)
    rows=[]
    try:
        for _ in range(60):
            try:
                opener.open("http://"+addr+"/healthz",timeout=1).read()
                break
            except OSError:
                time.sleep(.1)
        for name,q in [("benchA","榉木底座怎么配色？"),("benchB","榉木底座怎么配色？"),
                       ("old","后来装好了吗？"),("other","后来装好了吗？"),("old","晚安")]:
            start=len(requests)
            prompt={"session":name,"message":q}
            req=Request("http://"+addr+"/v1/chat",json.dumps(prompt).encode(),
                {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
            t=time.perf_counter()
            answer=json.load(opener.open(req,timeout=35))["reply"]
            data=requests[-1]
            raw=json.dumps(data["messages"],ensure_ascii=False)
            rows.append(dict(label=name,question=q,answer=answer,calls=len(requests)-start,
                elapsed_ms=round((time.perf_counter()-t)*1000,2),chars=len(raw),output_cap=data.get('max_tokens'),
                roles=[m['role'] for m in data['messages']],history_lines=raw.count('花市'),
                evidence=[k for k in ["青灰","米白","120GB","256GB"] if k in raw]))
        stories=[]
        captured=[]
        for case in cases:
            pos=len(requests)
            req=Request("http://"+addr+"/v1/chat",json.dumps({"session":"story-"+case["id"],"message":case["q"]}).encode(),
                 {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
            t=time.perf_counter()
            answer=json.load(opener.open(req,timeout=35))["reply"]
            text=json.dumps(requests[-1]["messages"],ensure_ascii=False)
            captured.append(dict(messages=requests[-1]["messages"],tools=requests[-1].get("tools",[])))
            stories.append(dict(case=case["id"],question=case["q"],calls=len(requests)-pos,ms=round((time.perf_counter()-t)*1000,2),
                missing=[w for w in case["needed"] if w not in text],unexpected=[w for w in case.get("exclude",[]) if w in text],
                ambiguous_hint="多个对象" in text,has_sources="原话出处" in text,chars=len(text)))
        costs={}
        if args.cost:
            for kind,text in [("repeated","榉木底座怎么配色？"),("casual","晚安")]:
                samples=[]
                prior=len(embedding_calls)
                pos=len(requests)
                for _ in range(8):
                    data={"session":"benchA","message":text}
                    req=Request("http://"+addr+"/v1/chat",json.dumps(data).encode(),
                        {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
                    t=time.perf_counter()
                    json.load(opener.open(req,timeout=35))
                    samples.append(round((time.perf_counter()-t)*1000,3))
                costs[kind]=dict(ms=samples,median_ms=round(sum(sorted(samples)[3:5])/2,3),
                    embedding_requests=len(embedding_calls)-prior,model_requests=len(requests)-pos)
        stress={}
        if args.stress:
            pos=len(requests)
            data={"session":"loop","message":"工具压力-847：请在待办里加一项核对回执，并标为完成，核实实际结果。"}
            req=Request("http://"+addr+"/v1/chat",json.dumps(data).encode(),
                {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
            answer=json.load(opener.open(req,timeout=35))["reply"]
            tool_rounds=[req for req in requests[pos:] if any("工具压力-847" in str(m.get("content")) for m in req["messages"])]
            assert len(tool_rounds)==3 and answer=="已核对工具回执", (len(tool_rounds), answer)
            for index,turn in enumerate(tool_rounds):
                assert turn["max_tokens"]<=768
                assert sum("工具压力-847" in str(m.get("content")) for m in turn["messages"])==1
                if index:
                    pair=turn["messages"][-2:]
                    assert pair[0]["tool_calls"][0]["id"]==pair[1]["tool_call_id"]=="call_probe"
            assert sql(f"select todos->0->>'status' from conversation_state where session_id='{sid('loop')}'")=="done"
            stress=dict(task_copies=[1,1,1],matched_pairs=2,tool_rounds=len(tool_rounds),total_calls=len(requests)-pos,
                        provider_output_limits=[r["max_tokens"] for r in tool_rounds],todo="done",reply=answer)
    finally:
        proc.terminate()
        proc.wait(timeout=15)
        server.shutdown()
    a,b=requests[:2]
    same=common(a["messages"],b["messages"])
    result=dict(stories=stories,costs=costs,stress=stress,common_messages=same,
                common_history=sum("相同对话片段" in m["content"] for m in a["messages"][:same]),
                common_bytes=common(*(json.dumps(d["messages"],ensure_ascii=False,separators=(",",":")).encode() for d in [a,b])),
                stable_tools=a.get("tools")==b.get("tools"),system_chars=len(a["messages"][0]["content"]),
                calls=len(requests),cached_tokens=None,actual_tokens=None,rows=rows)
    if args.story_capture:
        args.story_capture.write_text(json.dumps(captured,ensure_ascii=False),encoding="utf8")
    if args.capture:
        args.capture.write_text(json.dumps([dict(messages=req["messages"],tools=req.get("tools",[])) for req in requests[:5]],ensure_ascii=False),encoding="utf8")
    args.output.write_text(json.dumps(result,ensure_ascii=False,indent=2),encoding="utf8")
    print({k:v for k,v in result.items() if k not in ("rows","stories")})
    for r in rows:
        print(r["label"],r["calls"],r["history_lines"],r["evidence"],r["answer"])
