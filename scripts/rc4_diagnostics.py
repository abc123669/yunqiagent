"""Smoke-test diagnostic redaction with canaries, collecting no raw credentials."""
import os,sys,json,tempfile,subprocess as sp,uuid
from pathlib import Path
from rc2_lab import fresh_database,save

def probe(exe,out):
    exe=Path(exe).resolve(strict=True)
    with fresh_database() as (db,url), tempfile.TemporaryDirectory() as home:
        env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","COMSPEC","PATHEXT")}
        private="synthetic_"+uuid.uuid4().hex
        path="fixture_"+uuid.uuid4().hex
        env.update(HOME=home,USERPROFILE=home,DATABASE_URL=url,YQ_LLM_API_KEY="offline",YQ_LLM_MODEL="fixture",
            YQ_LLM_BASE_URL="http://127.0.0.1:1/"+path,YQ_LIFE_ENABLED="false",YQ_USAGE_ENABLED="false",
            YQ_CONTEXT_DISCOVERY="off",YQ_MAX_PROVIDER_ATTEMPTS="1",NO_PROXY="*",RUST_LOG="warn")
        opts=dict(env=env,cwd=home,capture_output=True,timeout=25,check=True)
        sp.run([exe,"migrate"],**opts)
        user=str(uuid.uuid4())
        def frame(kind,text=""):
            body=json.dumps(dict(kind=kind,session=user,input=text))+"\n"
            p=sp.run([exe,"desktop-stdio"],input=body.encode(),**opts)
            return p.stdout.decode(errors="replace"),p.stderr.decode(errors="replace")
        info,_=frame("info")
        frame("chat","/记住 模拟记录 access_token="+private)
        present=db.execute("select exists(select from memories where strpos(content,%s)>0)",(private,)).fetchone()[0]
        dump,_=frame("memories")
        stdout,stderr=frame("chat","天气怎么样")
        wire=stdout+stderr
        checks=dict(terminal_replay="terminal_replay" in info,stored=present,
            export_redacted=private not in dump and "模拟记录" in dump,
            fallback_warning="32768" in wire,endpoint_hidden=path not in wire)
        save(out,checks)
        print(checks)
if __name__=="__main__":probe(*sys.argv[1:])
