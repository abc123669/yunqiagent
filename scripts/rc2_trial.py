"""Windows local private trial: real Rust callback path, private PG cluster, local Ollama, no external Feishu."""
import argparse
import contextlib
import datetime as dt
import hashlib
import json
import os
import secrets
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import threading
import time
import uuid
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from urllib.request import Request
from urllib.parse import quote
from rc2_lab import Local, OPENER, post, save, MODEL

BASE=Path(__file__).resolve().parent
FLAGS=getattr(sp,"CREATE_NO_WINDOW",0)
def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        return s.getsockname()[1]
def until(fn,seconds):
    deadline=time.monotonic()+seconds
    while time.monotonic()<deadline:
        try:
            if fn():return True
        except OSError:pass
        time.sleep(.2)
    return False
def pg_bin():
    paths=[]
    if os.getenv("YQ_TRIAL_PG_BIN"):paths.append(Path(os.environ["YQ_TRIAL_PG_BIN"]))
    if shutil.which("pg_ctl"):paths.append(Path(shutil.which("pg_ctl")).parent)
    paths.extend(sorted(Path(os.environ.get("ProgramFiles","C:/Program Files")).glob("PostgreSQL/*/bin"),reverse=True))
    # Recognise previous YunqiAgent local test installs, never their data directories.
    paths.extend(sorted(Path.home().glob(".deepai-code/scratch/*/yunqi-pg-test/pgsql/bin"),reverse=True))
    for p in paths:
        if (p/"pg_ctl.exe").exists() and (p.parent/"lib/vector.dll").exists() and (p.parent/"share/extension/vector.control").exists():
            return p.resolve()
    raise SystemExit("需要本机 PostgreSQL 和 pgvector。将 YQ_TRIAL_PG_BIN 设为配好扩展的 bin 目录。")

@contextlib.contextmanager
def private_db(home):
    pg=pg_bin()
    env={k:v for k,v in os.environ.items() if k.upper() in ("SYSTEMDRIVE","TEMP","TMP","WINDIR","SYSTEMROOT","PATH","COMSPEC","PATHEXT")}
    env.update(HOME=str(home),USERPROFILE=str(home),PGCLIENTENCODING="UTF8")
    def command(exe,*args):
        sp.run([str(pg/(exe+".exe")),*map(str,args)],cwd=home,env=env,check=True,timeout=90,creationflags=FLAGS,
               stdout=sp.DEVNULL,stderr=sp.DEVNULL,stdin=sp.DEVNULL)
    password=home/"private-password"
    data=home/"postgres"
    if not data.exists():
        if not password.exists():password.write_text(secrets.token_hex(32),encoding="ascii")
        print("首次启动，正在创建独立的本地试用库。",flush=True)
        command("initdb","-D",data,"-U","local_trial","-A","scram-sha-256","--pwfile="+str(password),"-E","UTF8","--locale=C")
    if not password.is_file() or not (data/"PG_VERSION").is_file():raise SystemExit("本地试用数据不完整。请保留当前文件夹，先核对备份。")
    if (data/"postmaster.pid").exists():raise SystemExit("此试用库正在使用，或上次异常退出。请先核对本地试用进程，切勿删除数据库。")
    port=free_port()
    command("pg_ctl","-D",data,"-l",home/"postgres.log","-o",f"-h 127.0.0.1 -p {port} -c shared_buffers=48MB -c max_connections=24","-w","start")
    try:
        secret=quote(password.read_text(encoding="ascii").strip(),safe="")
        def scalar(statement):
            db_env=dict(env,PGHOST="127.0.0.1",PGPORT=str(port),PGUSER="local_trial",PGDATABASE="postgres",
                        PGPASSWORD=password.read_text(encoding="ascii").strip())
            return sp.check_output([str(pg/"psql.exe"),"-X","-At","-w","-v","ON_ERROR_STOP=1","-c",statement],
                env=db_env,cwd=home,timeout=8,creationflags=FLAGS,stdin=sp.DEVNULL,stderr=sp.DEVNULL).decode("utf8").strip()
        yield f"postgres://local_trial:{secret}@127.0.0.1:{port}/postgres",env,scalar
    finally:
        command("pg_ctl","-D",data,"-m","fast","-w","stop")

@contextlib.contextmanager
def local_model(name):
    server=shutil.which("ollama")
    if not server:raise SystemExit("本地试用需要 Ollama 和已安装的对话模型。")
    port=free_port()
    address=f"127.0.0.1:{port}"
    env={k:v for k,v in os.environ.items() if k.upper() in ("SYSTEMDRIVE","TEMP","TMP","WINDIR","SYSTEMROOT","PATH","COMSPEC","USERPROFILE","HOME","LOCALAPPDATA","APPDATA","OLLAMA_MODELS","PATHEXT","PROGRAMFILES","PROGRAMDATA")}
    env.update(OLLAMA_HOST=address,OLLAMA_NO_CLOUD="1",OLLAMA_NUM_PARALLEL="1",OLLAMA_MAX_LOADED_MODELS="1",OLLAMA_CONTEXT_LENGTH="8192",OLLAMA_FLASH_ATTENTION="1",NO_PROXY="*")
    os.environ["RC2_OLLAMA_PORT"]=str(port)
    proc=sp.Popen([server,"serve"],env=env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL,creationflags=FLAGS)
    def tags():
        with OPENER.open("http://"+address+"/api/tags",timeout=1) as r:return json.load(r)
    try:
        if not until(lambda:proc.poll() is None and "models" in tags(),50):raise SystemExit("专用本地推理端口没有启动。请检查 Ollama。")
        allowed=[m["name"] for m in tags()["models"] if not m.get("remote_host") and not m.get("remote_model") and "cloud" not in m["name"].lower()]
        if name not in allowed:raise SystemExit("找不到指定的本地模型。用 YQ_TRIAL_MODEL 指定已安装的本机标签。不会自动下载。")
        print("正在预热 "+name+"，首次加载可能需要几分钟。",flush=True)
        result=post("http://"+address+"/api/chat",{"model":name,"messages":[{"role":"user","content":"只输出数字 1"}],"think":False,"stream":False,
                "options":{"num_ctx":8192,"num_thread":2,"num_predict":8},"keep_alive":"40m"},timeout=390)
        if not result.get("message"):raise SystemExit("模型没有返回可用响应。")
        yield
    finally:
        if proc.poll() is None:
            with contextlib.suppress(Exception):
                post("http://"+address+"/api/generate",{"model":name,"keep_alive":0},timeout=10)
            proc.terminate()
        proc.wait(timeout=20)

class Bridge(Local):
    def do_POST(self):
        lab=self.server.lab
        if self.path.startswith("/open-apis/auth/"):
            q=json.loads(self.rfile.read(int(self.headers["content-length"])))
            if not secrets.compare_digest(q.get("app_secret",""),lab.platform):return self.respond({"code":1},403)
            return self.respond({"code":0,"tenant_access_token":lab.platform,"expire":7200})
        secret=lab.platform if self.path.startswith("/open-apis/im/") else lab.provider
        if not secrets.compare_digest(self.headers.get("Authorization",""),"Bearer "+secret):
            return self.respond({"code":1},403)
        return super().do_POST()

class Session:
    def __init__(self,model):
        self.model=model
        self.sent=deque(maxlen=0)
        self.calls=deque(maxlen=0)
        self.platform=secrets.token_hex(24)
        self.provider=secrets.token_hex(24)
        self.verify=secrets.token_hex(24)
        self.stub=None
        self.received=0
    def transport(self,event):
        if event["chat"]!="oc_local":return 403
        print("\n小云　"+event["text"]+"\n",flush=True)
        self.received+=1
        return None
    def send(self,addr,t):
        mid="om_"+uuid.uuid4().hex
        data=dict(schema="2.0",header=dict(event_type="im.message.receive_v1",token=self.verify,app_id="cli_private_trial"),
            event=dict(sender=dict(sender_type="user",sender_id=dict(open_id="ou_local")),
                message=dict(chat_type="p2p",chat_id="oc_local",message_type="text",message_id=mid,content=json.dumps({"text":t}))))
        post(addr,data,timeout=4)
        return mid

def loop(binary,home,revision,model,smoke):
    local=Session(model)
    counts=home/"trial-days.json"
    ledger=json.loads(counts.read_text(encoding="utf8")) if counts.exists() else {}
    with local_model(model),private_db(home) as (url,env,scalar),ThreadingHTTPServer(("127.0.0.1",0),Bridge) as srv:
        srv.lab=local
        threading.Thread(target=srv.serve_forever,daemon=True).start()
        env.update(DATABASE_URL=url,YQ_FEISHU_APP_ID="cli_private_trial",YQ_FEISHU_APP_SECRET=local.platform,
                 YQ_FEISHU_VERIFICATION_TOKEN=local.verify,RC2_LAB_PORT=str(srv.server_port),
                 YQ_LLM_API_KEY=local.provider,YQ_LLM_BASE_URL=f"http://127.0.0.1:{srv.server_port}/v1",
                 YQ_LLM_MODEL=model,YQ_LIFE_ENABLED="true",YQ_USAGE_ENABLED="false",RUST_LOG="warn",NO_PROXY="*")
        child=dict(env=env,cwd=home,stdout=sp.DEVNULL,stderr=sp.DEVNULL,stdin=sp.DEVNULL,creationflags=FLAGS)
        sp.run([str(binary),"migrate"],check=True,timeout=60,**child)
        addr=f"127.0.0.1:{free_port()}"
        callback="http://"+addr+"/feishu/event"
        app=sp.Popen([str(binary),"serve-feishu","--bind",addr,"--allow-chat","oc_local"],**child)
        try:
            if not until(lambda:app.poll() is None and post(callback,dict(type="url_verification",token=local.verify,challenge="ok"),1).get("challenge")=="ok",20):
                raise SystemExit("本地回环服务未启动。请检查是否重复启动。")
            print("\n小云在听。每次回车发一条，可以连续发。输入 /退出 结束。",flush=True)
            print("这里是本机模拟私聊。不会连接飞书或把对话发到云端。记录在 "+str(home),flush=True)
            if smoke:
                local.send(callback,"帮我")
                time.sleep(.75)
                last=local.send(callback,"用一句话说说雨后的草地。")
                if not until(lambda:scalar(f"select outcome from feishu_inbox where message_id='{last}'")=="accepted",130):raise SystemExit("合成回环未确认。")
                if local.received!=1:raise SystemExit("合成连发回归失败。")
                print("合成试聊通过，未计入试用天数。",flush=True)
                return
            while app.poll() is None:
                try:t=input().strip()
                except (EOFError,KeyboardInterrupt):break
                if t in ("/exit","/退出"):break
                if not t:continue
                try:local.send(callback,t)
                except OSError:
                    print("这条消息是否进队尚未确认，涉及操作请先核对。",flush=True)
                    continue
                dates=ledger.setdefault(revision,{})
                day=dt.date.today().isoformat()
                dates[day]=dates.get(day,0)+1
                save(counts,ledger)
            if not until(lambda:scalar("select count(*) from feishu_inbox where outcome in ('queued','processing')")=="0",125):
                print("还有未确认的处理，重新进入后请核对。",flush=True)
        finally:
            if app.poll() is None:app.terminate()
            app.wait(timeout=15)
            srv.shutdown()

if __name__=="__main__":
    ap=argparse.ArgumentParser()
    ap.add_argument("--smoke",action="store_true")
    ap.add_argument("--model",default=os.getenv("YQ_TRIAL_MODEL",MODEL))
    ap.add_argument("--binary",type=Path,default=BASE/"yunqiagent-lab.exe")
    opts=ap.parse_args()
    binary=opts.binary.resolve(strict=True)
    rev=binary.with_name("LAB_REVISION").read_text().strip()
    if not rev or binary.name.lower()!="yunqiagent-lab.exe":raise SystemExit("只能使用配套的回环测试程序。")
    try:
        if opts.smoke:
            with tempfile.TemporaryDirectory(prefix="rc2-smoke-") as temp:
                loop(binary,Path(temp),rev,opts.model,True)
        else:
            home=Path(os.getenv("YQ_TRIAL_ROOT",str(Path(os.environ["LOCALAPPDATA"])/"YunqiAgent-Homecoming-II"/"trial")))
            home.mkdir(exist_ok=True,parents=True)
            loop(binary,home.resolve(),rev,opts.model,False)
    except (OSError,sp.SubprocessError,ValueError) as exc:
        raise SystemExit("本机试用未能完成。请检查 PostgreSQL、pgvector、Ollama 和模型，保留本地试用目录。错误类型 "+type(exc).__name__) from None
