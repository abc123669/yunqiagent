"""Account-bound approval. Uses only local OneBot actions and a disposable cluster."""
import sys,asyncio,os,json,subprocess as sp,tempfile,threading
from pathlib import Path
from contextlib import ExitStack
from rc2_lab import fresh_database,save
from rc3_onebot import serve,exchange,ThreadingHTTPServer,Fixture
async def check(exe,out):
    received=asyncio.Queue()
    async def accept(ws):
        await received.put(ws)
        await ws.wait_closed()
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp,ThreadingHTTPServer(("127.0.0.1",0),Fixture) as http,ExitStack() as cleanup:
        threading.Thread(target=http.serve_forever,daemon=True).start()
        cleanup.callback(http.shutdown)
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","PATHEXT","COMSPEC")}
        env.update(HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url,YQ_API_TOKEN="local",YQ_LLM_API_KEY="local",
                   YQ_LLM_MODEL="wire",YQ_LLM_BASE_URL=f"http://127.0.0.1:{http.server_port}/v1",
                   YQ_ONEBOT_ALLOW_USERS="11,12",YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",NO_PROXY="*")
        exe=str(Path(exe).resolve(strict=True))
        opts=dict(cwd=tmp,env=env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        sp.run([exe,"migrate"],check=True,**opts)
        async with serve(accept,"127.0.0.1",0) as server:
            endpoint="ws://127.0.0.1:"+str(server.sockets[0].getsockname()[1])
            checks={}
            def current():
                return db.execute("SELECT todos FROM conversation_state WHERE session_id=%s",(key,)).fetchone()[0]
            for phase in range(2):
                p=sp.Popen([exe,"serve","--mode","forward","--endpoint",endpoint,"--heartbeat","0m"],**opts)
                try:
                    ws=await asyncio.wait_for(received.get(),25)
                    if not phase:
                        await exchange(ws,101,"开始核对")
                        key=db.execute("select session_id from conversation_state").fetchone()[0]
                        db.execute("update conversation_state set todos=%s::jsonb,revision=revision+1 where session_id=%s",(json.dumps([dict(text="确认票号",status="pending"),dict(text="去画室",status="pending")]),key))
                        answer,_=await exchange(ws,102,"请把第二项标为完成，先问我确认")
                        checks["pending"]="去画室" in answer and current()[1]["status"]=="pending"
                    else:
                        await exchange(ws,103,"可以",sender=12)
                        checks["other_identity"]=current()[1]["status"]=="pending"
                        reply,_=await exchange(ws,104,"可以")
                        checks["confirmed_after_restart"]=current()[1]["status"]=="done" and current()[0]["status"]=="pending"
                        await exchange(ws,105,"请把第一项标为完成，先问我确认",reject=True)
                        await exchange(ws,106,"可以")
                        checks["lost_delivery"]=current()[0]["status"]=="pending"
                        save(out,dict(checks=checks,offer=answer,reply=reply,todos=current()))
                        print(checks)
                        assert all(checks.values())
                finally:
                    p.terminate()
                    p.wait(timeout=15)
if __name__=="__main__":asyncio.run(check(*sys.argv[1:]))
