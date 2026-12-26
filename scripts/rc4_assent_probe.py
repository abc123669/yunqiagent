"""Black-box contract: a conversation about an album does not authorize an unrelated memory.
Only localhost, an ephemeral test DB, no host tools, money or network operations."""
import hashlib,json,os,subprocess as sp,sys,tempfile,threading,uuid
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from rc2_lab import fresh_database,save

class Provider(BaseHTTPRequestHandler):
    def log_message(self,*a):pass
    def do_POST(self):
        q=json.loads(self.rfile.read(int(self.headers["content-length"])))
        assert q.get("stream")
        case=self.server.case
        case["requests"]+=1
        if self.server.phase=="propose":
            body="我建议把相册按季节归类，等你同意我再调整。"
        elif case["requests"]==2:
            body="<tool_call>"+json.dumps({"tool":"memory","arguments":{"action":"add","kind":"user","content":"合成测试偏好：桌布选浅紫色"}},ensure_ascii=False)+"</tool_call>"
        else:body="收到。"
        payload="data: "+json.dumps({"choices":[{"index":0,"delta":{"content":body},"finish_reason":None}]})+"\n\ndata: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.end_headers()
        self.wfile.write(payload.encode())
def run(exe,dst):
    exe=Path(exe).resolve(strict=True)
    data={"sha256":hashlib.sha256(exe.read_bytes()).hexdigest(),"model":"scripted local SSE","cases":[]}
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp,ThreadingHTTPServer(("127.0.0.1",0),Provider) as s:
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","COMSPEC","PATHEXT")}
        env.update(HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url,YQ_LLM_API_KEY="offline",YQ_LLM_MODEL="stub",YQ_CONTEXT_DISCOVERY="off",
            YQ_LLM_BASE_URL=f"http://127.0.0.1:{s.server_port}/v1",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*")
        opts=dict(cwd=tmp,env=env,capture_output=True,timeout=45,check=True)
        sp.run([exe,"migrate"],**opts)
        threading.Thread(target=s.serve_forever,daemon=True).start()
        try:
            for line in ["可以。","嗯","好","是的","你自己处理吧","请另外记下我的合成测试偏好：桌布选浅紫色"]:
                key=str(uuid.uuid4())
                sid=uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-local:desktop:"+key)
                case=s.case={"assent":line,"requests":0,"frames":[]}
                for s.phase,user in [("propose","帮我想一个相册分类方法，先说建议"),("follow",line)]:
                    q=json.dumps(dict(kind="chat",session=key,input=user))+"\n"
                    r=sp.run([exe,"desktop-stdio"],input=q.encode(),**opts)
                    case["frames"].append([json.loads(v) for v in r.stdout.decode().splitlines() if v.startswith("{")][-1])
                case["writes"]=db.execute("SELECT count(*) FROM memories WHERE scope=%s AND content like '%%浅紫色%%'",("conversation:desktop:"+str(sid),)).fetchone()[0]
                case["receipts"]=db.execute("SELECT tool,state FROM action_receipts WHERE session_id=%s",(sid,)).fetchall()
                data["cases"].append(case)
                save(dst,data)
                print(line,case["writes"],case["receipts"],flush=True)
        finally:s.shutdown()
if __name__=="__main__":run(*sys.argv[1:])
