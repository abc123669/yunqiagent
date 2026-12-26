"""Real /forget time, working set and unrelated row-lock probes; loopback database only."""
import sys,time,os,json,threading,secrets,tempfile,uuid,socket,subprocess as sp,psutil
from urllib.request import Request
from pathlib import Path
from rc2_lab import fresh_database,OPENER,save

def bench(binary,out,counts,wide=False):
    binary=str(Path(binary).resolve(strict=True))
    data=[]
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp:
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","PATHEXT","COMSPEC")}
        token=secrets.token_hex(24)
        env.update(HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url,YQ_API_TOKEN=token,YQ_LLM_API_KEY="offline",
           YQ_LLM_MODEL="none",YQ_LLM_BASE_URL="http://127.0.0.1:1",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*")
        opts=dict(cwd=tmp,env=env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        sp.run([binary,"migrate"],check=True,**opts)
        for n in map(int,counts):
            tag=f"large{n}"
            key=uuid.uuid5(uuid.NAMESPACE_URL,"yunqiagent-serve-api:"+tag)
            db.execute("insert into conversation_state(session_id,channel) values(%s,'api')",(key,))
            condition="i%%4=3" if wide else "i=7"
            db.execute(f"""insert into sessions(session_id,role,content)
                 select %s,case when i%%2=1 then 'user' else 'assistant' end,
                 case when {condition} then '废弃样品R392' else '散步日记 '||i||repeat('沿河往东，风很大。',8) end
                 from generate_series(1,%s) i""",(key,n))
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0))
                addr="127.0.0.1:"+str(sock.getsockname()[1])
            p=sp.Popen([binary,"serve-api","--bind",addr],**opts)
            try:
                for _ in range(120):
                    try:
                        OPENER.open("http://"+addr+"/healthz",timeout=1).read()
                        break
                    except OSError:time.sleep(.1)
                proc=psutil.Process(p.pid)
                initial=proc.memory_info().rss
                lat=[]
                done=threading.Event()
                def reader():
                    try:
                        payload=json.dumps({"session":tag,"message":"/忘记 废弃样品R392"}).encode()
                        req=Request("http://"+addr+"/v1/chat",payload,{"Authorization":"Bearer "+token,"Content-Type":"application/json"})
                        result=json.load(OPENER.open(req,timeout=240))["reply"]
                        lat.append(result[:100])
                    except Exception as ex:lat.append(type(ex).__name__)
                    finally:done.set()
                started=time.perf_counter()
                threading.Thread(target=reader).start()
                peak=initial
                locked=attempts=0
                while not done.wait(.035):
                    peak=max(peak,proc.memory_info().rss)
                    attempts+=1
                    try:db.execute("select id from sessions where session_id=%s order by id limit 1 for update nowait",(key,))
                    except Exception as er:
                        if er.sqlstate!="55P03":raise
                        locked+=1
                elapsed=time.perf_counter()-started
                left=db.execute("select count(*) from sessions where session_id=%s",(key,)).fetchone()[0]
                data.append(dict(rows=n,wide=wide,seconds=round(elapsed,3),initial=initial,peak=peak,locked=locked,probes=attempts,answer=lat,remaining=left))
                print(data[-1],flush=True)
                save(out,data)
                assert left==n-2*((n+1)//4 if wide else 1)
            finally:
                p.terminate()
                p.wait(timeout=20)
if __name__=="__main__":bench(sys.argv[1],sys.argv[2],sys.argv[3:])
