"""Offline SSH bridge simulation. NDJSON in and out, fresh PG, isolated HOME."""
from contextlib import ExitStack
import json,os,sys,tempfile,threading,uuid,subprocess as sp
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from rc2_lab import fresh_database,save

class Model(BaseHTTPRequestHandler):
    prompts=[]
    def log_message(self,*a):pass
    def do_POST(self):
        msg=json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.prompts.append(json.dumps(msg["messages"],ensure_ascii=False))
        assert msg["stream"]
        if len(self.prompts)==1:
            value='先开始。<tool_call>{"tool":"time","arguments":{"action":"now","zone":"UTC"}}</tool_call>'
        else:value="处理完成。"
        frames=[{"choices":[{"index":0,"delta":{"content":s},"finish_reason":None}]} for s in [None,value[:4],value[4:]]]
        wire="".join("data: "+json.dumps(r)+"\n\n" for r in frames)+"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.end_headers()
        self.wfile.write(wire.encode())

def run(exe,out):
    exe=str(Path(exe).resolve(strict=True))
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp,ThreadingHTTPServer(("127.0.0.1",0),Model) as server, ExitStack() as stack:
        threading.Thread(target=server.serve_forever,daemon=True).start()
        stack.callback(server.shutdown)
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","COMSPEC","PATHEXT")}
        env.update(HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url,YQ_CONTEXT_DISCOVERY="off",
                   YQ_LLM_API_KEY="local",YQ_LLM_MODEL="stub",YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                   YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*")
        args=dict(cwd=tmp,env=env,capture_output=True,timeout=45,check=True)
        sp.run([exe,"migrate"],**args)
        a,b=str(uuid.uuid4()),str(uuid.uuid4())
        def ask(key,body=None):
            req={"kind":"memories" if body is None else "chat","session":key,"input":body}
            p=sp.run([exe,"desktop-stdio"],input=(json.dumps(req)+"\n").encode(),**args)
            return [json.loads(line) for line in p.stdout.decode().splitlines() if line.startswith("{")]
        first=ask(a,"青岚试验，查一下现在几点")
        second=ask(a,"继续")
        peer=ask(b,"继续")
        note=ask(a,"/记住 栗色小猫")
        local,other=ask(a),ask(b)
        removed=ask(a,"/忘记 栗色小猫")
        gone=ask(a)
        checks=dict(terminal_only="".join(x["text"] for x in first if x["type"]=="delta")=="处理完成。",
          receipt=db.execute("select count(*) from action_receipts where tool='time' and state='returned'").fetchone()[0]==1,
          restart=len(Model.prompts)>=4 and "青岚试验" in Model.prompts[2] and "青岚试验" not in Model.prompts[3],
          scope="栗色小猫" in str(local) and "栗色小猫" not in str(other) and "栗色小猫" not in str(gone))
        data=dict(provider="scripted SSE",checks=checks,first=first,second=second,peer=peer,note=note,removed=removed)
        save(out,data)
        print(checks)
        assert all(checks.values())
if __name__=="__main__":run(*sys.argv[1:])
