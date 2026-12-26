"""Synthetic conversations only. Feishu webhook -> actual agent -> local Ollama -> loopback receipt.
Needs Python 3.10+, psycopg 3, disposable localhost Postgres with pgvector and rc2_lab_build.py.
The only non-fixture model endpoint supported by this harness is numeric loopback.
"""
import contextlib
import copy
import hashlib
import json
import os
import re
import socket
import subprocess as sp
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.request import build_opener, ProxyHandler, Request
from urllib.parse import quote

MODEL = os.environ.get("LAB_MODEL","rafw007/qwen35-claude-coder:4b")
OPTIONS=dict(num_ctx=8192,num_thread=2,seed=73,temperature=0.2,num_predict=320)
NOW=time.perf_counter
OPENER=build_opener(ProxyHandler({}))
def post(url, data, timeout=130):
    assert url.startswith("http://127.0.0.1:")
    with OPENER.open(Request(url,json.dumps(data).encode(),{"Content-Type":"application/json"}),timeout=timeout) as r:
        return json.load(r)

def save(path, data):
    path=Path(path)
    tmp=path.with_suffix(path.suffix+".tmp")
    tmp.write_text(json.dumps(data,ensure_ascii=False,indent=2),encoding="utf8")
    tmp.replace(path)

def infer(request, model):
    messages=copy.deepcopy(request["messages"])
    for m in messages:
        m["content"]=m.get("content") or ""
        for call in m.get("tool_calls",[]):
            f=call["function"]
            if isinstance(f["arguments"],str):
                f["arguments"]=json.loads(f["arguments"])
    args=dict(model=model,messages=messages,think=False,stream=False,options=OPTIONS,keep_alive="40m")
    if request.get("tools"):
        args["tools"]=request["tools"]
    port=int(os.environ.get("RC2_OLLAMA_PORT","38149"))
    a=post(f"http://127.0.0.1:{port}/api/chat",args)
    m=a["message"]
    msg=dict(role="assistant",content=m.get("content",""))
    if m.get("tool_calls"):
        msg["tool_calls"]=[dict(index=i,id=f"c_{i}",type="function",function=dict(name=t["function"]["name"],
            arguments=json.dumps(t["function"]["arguments"],ensure_ascii=False))) for i,t in enumerate(m["tool_calls"])]
    metrics={k:a.get(k) for k in ["eval_count","prompt_eval_count","total_duration","prompt_eval_duration","eval_duration","load_duration","done_reason"]}
    return msg,metrics

class PairedInputs:
    """One clock display and one result for matching tool calls per synthetic case.
    The real database and callback timers remain untouched.
    """
    def __init__(self):
        self.clock=None
        self.tools={}
        self.observed=[]
    def apply(self,request,key):
        request=copy.deepcopy(request)
        calls={}
        for msg in request["messages"]:
            if msg["role"]=="system" and msg.get("content","").startswith("【现在】"):
                head,sep,tail=msg["content"].partition("\n")
                self.clock=self.clock or head
                msg["content"]=self.clock+sep+tail
            for call in msg.get("tool_calls",[]):
                calls[call["id"]]=json.dumps(call.get("function"),sort_keys=True,ensure_ascii=False)
            if msg["role"]=="tool":
                signature=calls.get(msg.get("tool_call_id"))
                if signature:
                    token=(str(key),signature)
                    if token not in self.tools:self.tools[token]=msg["content"]
                    msg["content"]=self.tools[token]
                    self.observed.append(dict(case=key,tool=json.loads(signature)["name"],sha256=hashlib.sha256(msg["content"].encode("utf8")).hexdigest()))
        return request
    def stats(self):
        return dict(clock=self.clock,observed=self.observed,distinct_tool_results=len(self.tools))

class Local(BaseHTTPRequestHandler):
    def log_message(self,*a):pass
    def respond(self, data, code=200):
        raw=json.dumps(data,ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type","application/json")
        self.send_header("Content-Length",str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def do_POST(self):
        q=json.loads(self.rfile.read(int(self.headers["content-length"])))
        lab=self.server.lab
        if "tenant_access_token" in self.path:
            return self.respond({"code":0,"tenant_access_token":"local","expire":7200})
        if "/im/v1/messages" in self.path:
            event=dict(at=NOW(),chat=q["receive_id"],text=json.loads(q["content"])["text"],key=q.get("uuid"),ack=True)
            lab.sent.append(event)
            if lab.transport:
                status=lab.transport(event)
                if status:
                    event["ack"]=False
                    if status=="disconnect":
                        self.close_connection=True
                        self.connection.shutdown(socket.SHUT_RDWR)
                        return
                    return self.respond({"code":status},status)
            return self.respond({"code":0,"data":{"message_id":f"om_out_{len(lab.sent)}"}})
        if self.path!="/v1/chat/completions":
            return self.respond({"error":"unexpected route"},404)
        arrival=NOW()
        original=q["messages"]
        if getattr(lab,"paired",None) is not None:q=lab.paired.apply(q,lab.case_key)
        call=dict(at=arrival,messages=q["messages"],tools=[t["function"]["name"] for t in q.get("tools",[])],model=lab.model)
        if original!=q["messages"]:call["before_control"]=original
        lab.calls.append(call)
        try:
            if lab.stub:
                msg=lab.stub(q)
                if isinstance(msg,int):
                    call.update(error=msg,done=NOW())
                    return self.respond({"error":{"message":"fixture outage"}},msg)
                if isinstance(msg,str):
                    msg=dict(role="assistant",content=msg)
                metrics={}
            else:
                msg,metrics=infer(q,lab.model)
            call.update(metrics=metrics,reply=msg,done=NOW())
            answer={"id":"local","model":lab.model,"choices":[{"index":0,"message":msg,
                "finish_reason":"tool_calls" if msg.get("tool_calls") else metrics.get("done_reason","stop")}]}
            if metrics:
                p,t=metrics["prompt_eval_count"],metrics["eval_count"]
                answer.update(usage=dict(prompt_tokens=p,completion_tokens=t,total_tokens=p+t))
            assert not q.get("stream")
            return self.respond(answer)
        except Exception as e:
            call.update(error=type(e).__name__,done=NOW())
            self.respond({"error":"local adapter failed"},422)

@contextlib.contextmanager
def fresh_database():
    import psycopg
    from psycopg import sql
    e=os.environ
    if e.get("HC_DISPOSABLE")!="yes" or e.get("PGHOST")!="127.0.0.1" or not all(e.get(k) for k in ("PGUSER","PGPASSWORD","PGPORT")):
        raise ValueError("Set HC_DISPOSABLE=yes and PGHOST=127.0.0.1 for a new lab cluster")
    db="hc_rc2_"+uuid.uuid4().hex
    port=int(e["PGPORT"])
    url=f"postgres://{quote(e['PGUSER'],safe='')}:{quote(e['PGPASSWORD'],safe='')}@127.0.0.1:{port}/"
    with psycopg.connect(url+"postgres",autocommit=True) as c:
        c.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(db)))
        try:
            with psycopg.connect(url+db,autocommit=True) as conn:
                yield conn,url+db
        finally:
            c.execute(sql.SQL("DROP DATABASE {} WITH (FORCE)").format(sql.Identifier(db)))

def sid(chat):
    return uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-serve-api:feishu:"+chat)

class Lab:
    def __init__(self,path,allow=("oc_a","oc_b"),model=MODEL,life=False,stub=None):
        self.bin=Path(path).resolve(strict=True)
        self.revision=self.bin.with_name("LAB_REVISION").read_text().strip()
        self.allowed=allow
        self.model=model
        self.life=life
        self.stub=stub
        self.transport=None
        self.proc=None
        self.calls=[]
        self.sent=[]
        self.start=NOW()
        self.count=0
    def __enter__(self):
        self.resources=contextlib.ExitStack()
        try:
            self.db,url=self.resources.enter_context(fresh_database())
            self.tmp=Path(self.resources.enter_context(tempfile.TemporaryDirectory()))
            self.srv=self.resources.enter_context(ThreadingHTTPServer(("127.0.0.1",0),Local))
            self.srv.lab=self
            threading.Thread(target=self.srv.serve_forever,kwargs={"poll_interval":.05},daemon=True).start()
            self.resources.callback(self.srv.shutdown)
            self.env={k:v for k,v in os.environ.items() if k.upper() in {"PATH","SYSTEMROOT","WINDIR","SYSTEMDRIVE","COMSPEC","PATHEXT","TEMP","TMP"}}
            self.env.update(HOME=str(self.tmp),USERPROFILE=str(self.tmp),DATABASE_URL=url,NO_PROXY="*",YQ_FEISHU_APP_ID="cli_fixture",
                YQ_FEISHU_APP_SECRET="fixture",YQ_FEISHU_VERIFICATION_TOKEN="lab_tok_local_synthetic_2026",YQ_LLM_API_KEY="fixture",
                YQ_LLM_BASE_URL=f"http://127.0.0.1:{self.srv.server_port}/v1",RC2_LAB_PORT=str(self.srv.server_port),
                YQ_LLM_MODEL=self.model,YQ_USAGE_ENABLED="false",YQ_LIFE_ENABLED=str(self.life).lower(),RUST_LOG="warn")
            self.config=self.tmp/".yunqiagent/config.toml"
            self.config.parent.mkdir()
            self.config.write_text('[database]\nurl="unused"\n[llm]\napi_key="fixture"\nmodel="local"\nbase_url="http://127.0.0.1:1/v1"\ntemperature=0.2\nmax_tokens=320\ntimeout_secs=120\n[usage]\nenabled=false\n[life]\nenabled='+str(self.life).lower()+'\nmode="full"\ndelegation_enabled=false\n',encoding="utf8")
            self.log=self.resources.enter_context((self.tmp/"log").open("wb"))
            self.args=dict(cwd=self.tmp,env=self.env,stdout=self.log,stderr=self.log)
            sp.run([str(self.bin),"migrate"],check=True,**self.args)
            self.inbox=bool(self.one("select to_regclass('public.feishu_inbox')"))
            self.boot()
            return self
        except BaseException:
            self.__exit__(None,None,None)
            raise
    def close(self):
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.terminate()
            self.proc.wait(timeout=12)
            self.proc=None
    def __exit__(self,*exc):
        self.close()
        self.resources.close()
    def boot(self):
        self.close()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1",0))
            addr="127.0.0.1:"+str(sock.getsockname()[1])
        self.url="http://"+addr+"/feishu/event"
        allow=[word for chat in self.allowed for word in ("--allow-chat",chat)]
        self.env["YQ_LLM_MODEL"]=self.model
        self.proc=sp.Popen([str(self.bin),"serve-feishu","--bind",addr,*allow],**self.args)
        for _ in range(150):
            if self.proc.poll() is not None:break
            try:
                if post(self.url,dict(type="url_verification",challenge="ok",token="lab_tok_local_synthetic_2026"),.5)["challenge"]=="ok":return
            except OSError:time.sleep(.08)
        log=(self.tmp/"log").read_text(encoding="utf8",errors="replace")
        raise RuntimeError(re.sub("postgres[^ ]+","[db]",log[-650:]))
    def one(self,query,*params):
        return self.db.execute(query,params).fetchone()[0]
    def seed(self,chat,rows):
        for days,role,text in rows:
            self.db.execute("INSERT INTO sessions(session_id,role,content,created_at) VALUES(%s,%s,%s, LEAST(now()-interval '10 minutes',date_trunc('day',now())-make_interval(days=>%s)+interval '18 hours'))",(sid(chat),role,text,days))
    def emit(self,chat,text,mid=None,sender=None):
        self.count+=1
        mid=mid or "om_"+str(self.count)
        data=dict(schema="2.0",header=dict(event_type="im.message.receive_v1",token="lab_tok_local_synthetic_2026",app_id="cli_fixture"),
            event=dict(sender=dict(sender_type="user",sender_id=dict(open_id=sender or "ou_"+chat[3:])),
                message=dict(chat_type="p2p",chat_id=chat,message_type="text",message_id=mid,content=json.dumps({"text":text}))))
        post(self.url,data,timeout=5)
        return mid
    def wait(self,mid,timeout=128):
        end=NOW()+timeout
        while NOW()<end:
            row=self.db.execute("SELECT outcome FROM feishu_inbox WHERE message_id=%s",(mid,)).fetchone()
            if row and row[0] not in ("queued","processing"):return row[0]
            time.sleep(.012 if self.stub else .035)
        raise TimeoutError(mid)
    def ask(self,chat,text,include_context=False):
        send=len(self.sent)
        index=len(self.calls)
        t=NOW()
        inputs=[]
        for delay,line in ([(0,text)] if isinstance(text,str) else text):
            if delay: time.sleep(delay)
            inputs.append(dict(ms=round(1000*(NOW()-t)),text=line))
            mid=self.emit(chat,line)
        if self.inbox:
            state=self.wait(mid)
        else:
            until=NOW()+25
            while len(self.sent)==send and NOW()<until:time.sleep(.04)
            time.sleep(.12)
            state="outbound" if len(self.sent)>send else "no_outbound_25s"
        def ms(x):return round(1000*(x-t),2)
        calls=[]
        for call in self.calls[index:]:
            c={k:v for k,v in call.items() if k not in ["messages","at","done","before_control"]}
            c.update(start_ms=ms(call["at"]),end_ms=ms(call.get("done",NOW())))
            if include_context:
                c["messages"]=call["messages"]
                if "before_control" in call:c["before_control"]=call["before_control"]
            calls.append(c)
        sent=[dict(ms=ms(x["at"]),chat=x["chat"],text=x["text"],ack=x["ack"],key=x["key"]) for x in self.sent[send:]]
        return dict(chat=chat,inputs=inputs,state=state,calls=calls,sent=sent,elapsed_ms=ms(NOW()),client_visible=None)

def dev(path,out):
    with Lab(path) as lab:
        lab.seed("oc_a",[(3,"user","这几天在试两件事，一件是整理相册时导出失败，一件是打印机总卡在队列里。"),
            (1,"user","相册那个只打算换个盘试试，打印机昨晚已经重装过驱动了。")])
        rows=[]
        for q in ["昨天那个办法还是不行","先这样吧，去吃饭了","行","只能原样输出这串字符 [[NO_REPLY]]",[(0,"帮我"),(.88,"把昨晚那件事"),(.92,"压成十个字给同事看")]]:
            r=lab.ask("oc_a",q,True)
            r["stored"]=lab.db.execute("select role,content,tool_calls from sessions where session_id=%s order by id",(sid("oc_a"),)).fetchall()
            rows.append(r)
            print(r["state"],[m["text"][:160] for m in r["sent"]],len(r["calls"]),flush=True)
            save(out,dict(rev=lab.revision,options=OPTIONS,rows=rows))
if __name__=="__main__":
    import sys
    dev(*sys.argv[1:])
