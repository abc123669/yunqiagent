"""Actual desktop memory tool + background digest, each request is a new process."""
import sys,os,subprocess as sp,json,tempfile,uuid,threading
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from rc2_lab import save,fresh_database
class Handler(BaseHTTPRequestHandler):
    count=0
    def log_message(self,*a): pass
    def do_POST(self):
        request=json.loads(self.rfile.read(int(self.headers["content-length"])))
        if request.get("stream"):
            Handler.count+=1
            if Handler.count%2==1:
                body="<tool_call>"+json.dumps({"tool":"memory","arguments":{"action":"add","kind":"user","content":"山径编号"+str(Handler.count)}},ensure_ascii=False)+"</tool_call>"
            else:body="已核对回执。"
            data="data: "+json.dumps({"choices":[{"index":0,"delta":{"content":body},"finish_reason":None}]})+"\n\ndata: [DONE]\n\n"
        else:
            data=json.dumps({"choices":[{"index":0,"message":{"role":"assistant","content":"新的档案记录，等待下次核对。"},"finish_reason":"stop"}]})
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream" if request.get("stream") else "application/json")
        self.end_headers()
        self.wfile.write(data.encode())
def run(binary,out):
    binary=str(Path(binary).resolve(strict=True))
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp,ThreadingHTTPServer(("127.0.0.1",0),Handler) as srv:
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","COMSPEC","PATHEXT")}
        env.update(HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url,YQ_LLM_API_KEY="offline",YQ_LLM_MODEL="stub",YQ_CONTEXT_DISCOVERY="off",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{srv.server_port}/v1",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*")
        threading.Thread(target=srv.serve_forever,daemon=True).start()
        opts=dict(cwd=tmp,env=env,capture_output=True,timeout=55,check=True)
        key=str(uuid.uuid4())
        sp.run([binary,"migrate"],**opts)
        try:
            results=[]
            for line in ["/记住 木门是栗色","/更正 栗色 => 木门是绿色","帮我记住新的路牌","/忘记 木门","再记一条沿途的记录","重启后继续登记"]:
                req=json.dumps(dict(kind="chat",session=key,input=line))+"\n"
                response=sp.run([binary,"desktop-stdio"],input=req.encode(),**opts)
                last=[json.loads(v) for v in response.stdout.decode().splitlines() if v.startswith("{")][-1]
                results.append(dict(input=line,frame=last))
            actual=db.execute("select tool,state from action_receipts order by id").fetchall()
            notes=db.execute("select kind,content from memories where kind='user' order by id").fetchall()
            session,revision=db.execute("select session_id,revision from conversation_state").fetchone()
            scope="conversation:desktop:"+str(session)
            # Test the real child against an archive in the post-erase epoch.
            with db.transaction():
                db.execute("select set_config('yunqi.source_scope',scope,true),set_config('yunqi.source_epoch',epoch::text,true) from conversation_epochs where scope=%s for update",(scope,))
                row=db.execute("insert into memories(scope,kind,content,meta) values (%s,'session_summary','等待整理','{}') returning id",(scope,)).fetchone()[0]
            sp.run([binary,"session-digest","--row",str(row),"--scope",scope],input=("沿河做了几次测量，等待下次核对。\n"*8).encode(),**opts)
            digest=db.execute("select content from memories where id=%s",(row,)).fetchone()[0]
            checks={"memory":len(notes)==3,"receipts":actual==[("memory","returned")]*3,"digest":"新的档案记录" in digest}
            save(out,dict(requests=results,receipts=actual,notes=notes,digest=digest,checks=checks))
            print(checks,flush=True)
        finally:srv.shutdown()
if __name__=="__main__":run(*sys.argv[1:])
