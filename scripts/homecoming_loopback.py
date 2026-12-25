"""Offline synthetic transport regression. Use a separate fresh hc_* database per build."""
import argparse
import json
import math
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import Request, build_opener, ProxyHandler
from urllib.parse import urlparse

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("output", type=Path)
parser.add_argument("--seed-current",action="store_true",help="Seed an in-scope matching memory for every benchmark label")
parser.add_argument("--memory", action="store_true")
parser.add_argument("--rounds", type=int, default=100)
args = parser.parse_args() if __name__=="__main__" else None
calls = []
contexts = []
canary = "foreign_scarlet_72916"
opener = build_opener(ProxyHandler({}))


class FakeModel(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if getattr(self.server,"offline",False):
            self.send_error(422,"fixture offline")
            return
        payload = json.dumps(req, ensure_ascii=False)
        if args and args.memory:
            contexts.append(payload)
        # Only a deterministic echo; no assertions about language quality or inference speed.
        hits = re.findall(r"HC[0-9]{5}", payload)
        answer = "已核对票号 " + (hits[-1] if hits else "missing")
        time.sleep(0.012)
        msg = {"role": "assistant", "content": answer}
        body = {"id":"local", "model":"fixture","choices":[{"index":0,"message":msg,"finish_reason":"stop"}]}
        mime = "application/json"
        if req.get("stream"):
            mime = "text/event-stream"
            delta = {"id":"local","choices":[{"index":0,"delta":msg,"finish_reason":None}]}
            stop = {"id":"local","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}
            raw = ("data: "+json.dumps(delta)+"\n\ndata: "+json.dumps(stop)+"\n\ndata: [DONE]\n\n").encode()
        else:
            raw = json.dumps(body,ensure_ascii=False).encode()
        calls.append((time.perf_counter(),len(payload),canary in payload,re.findall(r"private_fixture_([0-9])",payload)))
        self.send_response(200)
        self.send_header("Content-Type",mime)
        self.send_header("Content-Length",str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def percentile(data,p):
    if not data:
        return None
    return round(sorted(data)[math.ceil(p*len(data))-1],2)


def run():
    url = os.environ["YQ_TEST_DATABASE_URL"]
    db = urlparse(url)
    if db.hostname != "127.0.0.1" or not re.fullmatch(r"/hc_[a-z0-9_]+",db.path):
        raise SystemExit("Requires a fresh disposable hc_* database on 127.0.0.1")
    binary = str(args.binary.resolve(strict=True))
    token = secrets.token_hex(24)
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1",0),FakeModel) as model:
        env = {k:v for k,v in os.environ.items() if not k.upper().startswith(("YQ_","YUNQI_","OPENAI_"))}
        env.update(HOME=directory, DATABASE_URL=url,YQ_API_TOKEN=token,YQ_LLM_API_KEY="local-test-only",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{model.server_port}/v1",YQ_LLM_MODEL="fixture",
                   NO_PROXY="127.0.0.1,localhost",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",
                   PGHOST=db.hostname,PGPORT=str(db.port or 5432),PGDATABASE=db.path[1:],
                   PGUSER=db.username,PGPASSWORD=db.password or "")
        child = dict(cwd=directory,env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        subprocess.run([binary,"migrate"],check=True,**child)
        def sql(query):
            return subprocess.check_output(["psql","-X","-A","-t","-v","ON_ERROR_STOP=1"],input=query.encode("utf-8"),
                env=env,cwd=directory).decode().strip()
        if sql("SELECT (SELECT count(*) FROM sessions)+(SELECT count(*) FROM memories)") != "0":
            raise SystemExit("Not an empty fixture database")
        sql(f"INSERT INTO memories(kind,scope,content) VALUES ('user','conversation:feishu:other','雾杉车站 {canary}')")
        if args.seed_current:
            seeds=[str(uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-serve-api:bench-"+str(i))) for i in range(10)]
            sql("INSERT INTO memories(kind,scope,content) VALUES "+",".join(
                f"('user','conversation:api:{key}','雾杉车站 private_fixture_{idx}')" for idx,key in enumerate(seeds)))
        threading.Thread(target=model.serve_forever,daemon=True).start()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1",0))
            addr="127.0.0.1:"+str(sock.getsockname()[1])
        proc=subprocess.Popen([binary,"serve-api","--bind",addr],**child)
        rows=[]
        try:
            for _ in range(50):
                if proc.poll() is not None:
                    raise RuntimeError("service failed at startup")
                try:
                    opener.open("http://"+addr+"/healthz",timeout=1).read()
                    break
                except OSError:
                    time.sleep(.1)
            if args and args.memory:
                samples=json.loads(Path(__file__).with_name("homecoming_cases.json").read_text(encoding="utf8"))
                def ask(label,text):
                    data={"session":"eval-"+label,"message":text}
                    request=Request("http://"+addr+"/v1/chat",json.dumps(data).encode(),
                        {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
                    return json.load(opener.open(request,timeout=30))["reply"]
                for kind,label,seed,q,key,*rest in samples:
                    if seed:
                        assert "已在当前会话" in ask(label,"/记住 "+seed)
                    if rest and rest[0]:
                        assert "已" in ask(label,rest[0])
                assert not contexts, "commands must not reach the model"
                for index,(kind,label,seed,q,key,*rest) in enumerate(samples):
                    previous=len(contexts)
                    ask(label,q)
                    assert len(contexts)==previous+1
                    forbidden=rest[1] if rest else ""
                    seen=contexts[-1]
                    rows.append(dict(index=index+1,kind=kind,
                        expected_in_prompt=(key in seen) if key else None,
                        forbidden_in_prompt=(forbidden in seen) if forbidden else None,
                        foreign_prompt=canary in seen))
                args.output.write_text(json.dumps(rows,ensure_ascii=False,indent=2),encoding="utf8")
                print("recall",sum(bool(r["expected_in_prompt"]) for r in rows[:20]),
                      "of 20, prohibited",sum(bool(r["forbidden_in_prompt"]) for r in rows),
                      "foreign",sum(r["foreign_prompt"] for r in rows))
                return
            for i in range(args.rounds+5):
                label=f"HC{i:05d}"
                data={"session":f"bench-{i%10}","message":f"请核对雾杉车站的票号 {label}，只报票号。"}
                request=Request("http://"+addr+"/v1/chat",json.dumps(data).encode(),
                    {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
                start=len(calls)
                t=time.perf_counter()
                reply=json.load(opener.open(request,timeout=30))["reply"]
                elapsed=(time.perf_counter()-t)*1000
                chunk=calls[start:]
                if i>=5:
                    rows.append(dict(round=i-5,calls=len(chunk),valid=label in reply,
                        foreign_prompt=any(c[2] for c in chunk),
                        current_evidence=any(str(i%10) in c[3] for c in chunk),wrong_owner=any(any(int(k)!=i%10 for k in c[3]) for c in chunk),
                        ms=round(elapsed,3),request_chars=sum(c[1] for c in chunk),
                        fixture_first_ms=round((chunk[0][0]-t)*1000,3) if chunk else None))
        finally:
            proc.terminate()
            proc.wait(timeout=15)
            model.shutdown()
    result=dict(rounds=len(rows),valid=sum(r["valid"] for r in rows),one_call=sum(r["calls"]==1 for r in rows),
        foreign_prompt=sum(r["foreign_prompt"] for r in rows),current_evidence=sum(r["current_evidence"] for r in rows),wrong_owner=sum(r["wrong_owner"] for r in rows),model="local fixture, 12ms",
        tokens=None,cache=None,client="HTTP JSON (first complete reply = round end)")
    for key in ["fixture_first_ms","ms","request_chars"]:
        values=[r[key] for r in rows if r[key] is not None]
        result[key]={str(p):percentile(values,p/100) for p in [50,95]}
    args.output.write_text(json.dumps(dict(summary=result,rows=rows),indent=2),encoding="utf-8")
    print(json.dumps(result))


if __name__=="__main__":
    run()
