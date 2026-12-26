"""Two colliding legacy API labels, one blocked provider, one separate user."""
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from urllib.request import Request
import uuid,threading,subprocess as sp,os,secrets,sys,time,tempfile,json,socket
from rc2_lab import OPENER,fresh_database,save
class Slow(BaseHTTPRequestHandler):
    blocked=threading.Event()
    release=threading.Event()
    def log_message(self,*a):pass
    def do_POST(self):
        req=json.loads(self.rfile.read(int(self.headers["content-length"])))
        msg=req["messages"][-1]["content"]
        if "等闸" in msg:
            self.blocked.set()
            self.release.wait(10)
        body=json.dumps({"choices":[{"index":0,"message":{"role":"assistant","content":msg},"finish_reason":"stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Length",str(len(body)))
        self.send_header("Content-Type","application/json")
        self.end_headers()
        self.wfile.write(body)
def run(binary,out):
    def old_lane(name):
        return uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-serve-api:"+name).bytes[0]%4
    a="brush"
    b=next(str(i) for i in range(200) if old_lane(str(i))==old_lane(a))
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as home,ThreadingHTTPServer(("127.0.0.1",0),Slow) as llm:
        token=secrets.token_hex(24)
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","PATHEXT","COMSPEC")}
        env.update(HOME=home,USERPROFILE=home,DATABASE_URL=url,YQ_API_TOKEN=token,YQ_LLM_API_KEY="offline",
           YQ_LLM_MODEL="stub",YQ_LLM_BASE_URL=f"http://127.0.0.1:{llm.server_port}/v1",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*",YQ_CONTEXT_DISCOVERY="off")
        opts=dict(cwd=home,env=env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        binary=str(Path(binary).resolve(strict=True))
        sp.run([binary,"migrate"],check=True,**opts)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1",0))
            addr="127.0.0.1:"+str(sock.getsockname()[1])
        threading.Thread(target=llm.serve_forever,daemon=True).start()
        p=sp.Popen([binary,"serve-api","--bind",addr],**opts)
        results={}
        try:
            for _ in range(140):
                try:
                    OPENER.open("http://"+addr+"/healthz",timeout=1).read()
                    break
                except OSError:time.sleep(.1)
            def ask(who,msg):
                start=time.monotonic()
                payload=json.dumps({"session":who,"message":msg}).encode()
                req=Request("http://"+addr+"/v1/chat",payload,{"Authorization":"Bearer "+token,"Content-Type":"application/json"})
                text=json.load(OPENER.open(req,timeout=30))["reply"]
                results[msg]=dict(reply=text,seconds=time.monotonic()-start)
            slow=threading.Thread(target=ask,args=(a,"等闸"))
            slow.start()
            assert Slow.blocked.wait(12)
            fast=threading.Thread(target=ask,args=(b,"另一边的记录"))
            fast.start()
            fast.join(2)
            passed=not fast.is_alive()
            Slow.release.set()
            slow.join(12)
            fast.join(12)
            assert all(results[s]["reply"]==s for s in ["等闸","另一边的记录"])
            save(out,dict(results=results,distinct_users_concurrent=passed,previous_lane=old_lane(a)))
        finally:
            p.terminate()
            p.wait(timeout=12)
            llm.shutdown()
if __name__=="__main__":run(*sys.argv[1:])
