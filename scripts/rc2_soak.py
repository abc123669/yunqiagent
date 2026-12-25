"""Offline soak using the candidate executable and its own disposable PostgreSQL cluster.

Requires Python 3.10+, psutil, PG17 with vector and PG binaries on PATH.
Use a new output directory. No existing PG cluster or HOME is used.
"""
import argparse
import csv
from datetime import datetime, timezone
import hashlib
import json
from math import ceil
import os
from pathlib import Path
import secrets
import socket
from statistics import mean, median
import subprocess as sp
import tempfile
import threading
import time
from urllib.request import Request
import psutil
from homecoming_loopback import FakeModel, ThreadingHTTPServer, calls, opener

class LocalOnly(FakeModel):
    attempts=0
    auth=0
    def do_POST(self):
        if "tenant_access_token" in self.path:
            self.rfile.read(int(self.headers["content-length"]))
            LocalOnly.auth+=1
            raw=b'{"code":0,"tenant_access_token":"not-external","expire":7200}'
            self.send_response(200)
            self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(raw)))
            self.end_headers();self.wfile.write(raw)
            return
        LocalOnly.attempts+=1
        return super().do_POST()


parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary",type=Path)
parser.add_argument("out",type=Path)
parser.add_argument("--mode",choices=["residence","fault","idle"],required=True)
parser.add_argument("--seconds",type=int)
parser.add_argument("--interval",type=int,default=30)
parser.add_argument("--cores",help="two comma-separated allowed logical CPU IDs, process and child affinity only")
parser.add_argument("--revision",required=True)
args=parser.parse_args()
if args.cores:
    cpus=[int(k) for k in args.cores.split(",")]
    if len(set(cpus))!=2:raise SystemExit("supply two different logical CPUs")
    psutil.Process().cpu_affinity(cpus)

duration=args.seconds or (86400 if args.mode=="residence" else 7200)
if duration<60 or not 5<=args.interval<=60:
    raise SystemExit("minimum duration 60s, interval 5–60s")
binary=args.binary.resolve(strict=True)
out=args.out.resolve()
if args.mode=="idle" and binary.with_name("LAB_REVISION").read_text().strip()!=args.revision:
    raise SystemExit("idle requires rc2_lab_build.py with an exact revision")
out.mkdir(parents=True,exist_ok=False)
password=secrets.token_hex(32)
token=secrets.token_hex(24)
env={k:v for k,v in os.environ.items() if k.upper() in {"PATH","SYSTEMROOT","WINDIR","SYSTEMDRIVE","COMSPEC","PATHEXT","TEMP","TMP"}}
env["RUST_LOG"]="info"
env["PGCLIENTENCODING"]="UTF8"



def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        return s.getsockname()[1]


def report(**values):
    record.update(values,updated=datetime.now(timezone.utc).isoformat())
    tmp=out/"status.tmp"
    tmp.write_text(json.dumps(record,indent=2),encoding="utf8")
    for retry in range(8):
        try:tmp.replace(out/"status.json");break
        except PermissionError:
            if retry==7:raise
            time.sleep(.05)


record=dict(mode=args.mode,planned_seconds=duration,started=datetime.now(timezone.utc).isoformat(),
            pid=os.getpid(),revision=args.revision,cpu_affinity=psutil.Process().cpu_affinity(),host_ram_mib=round(psutil.virtual_memory().total/2**20),
            binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
            transport="loopback serve-api + local fixture model; no remote delivery",
            status="starting",failures=0,gaps=0,model_outages=0,recoveries=0)
report()
pg_port=port()
api_port=port()
addr=f"127.0.0.1:{api_port}"
pg_running=False
app=None


def command(*cmd):
    sp.run(cmd,cwd=home,env=env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL,check=True,timeout=300 if cmd[0]=='initdb' else 90)


def db(on):
    global pg_running
    if on:
        command("pg_ctl","-D",str(data),"-l",str(home/"pg.log"),"-o",
                f"-h 127.0.0.1 -p {pg_port} -c shared_buffers=48MB -c max_connections=20","-w","start")
    else:
        command("pg_ctl","-D",str(data),"-m","fast","-w","stop")
    pg_running=on


def start():
    global app
    if app is not None:
        app.terminate()
        app.wait(timeout=15)
    argv=([str(binary),"serve-feishu","--allow-chat","oc_local","--bind",addr] if args.mode=="idle"
          else [str(binary),"serve-api","--bind",addr])
    with (home/"session.log").open("ab") as app_log:
        app=sp.Popen(argv,env=env,cwd=home,stdin=sp.DEVNULL,stdout=app_log,stderr=app_log)
    for _ in range(150):
        if app.poll() is not None:
            raise RuntimeError("process failed at startup")
        try:
            if args.mode=="idle":
                handshake=Request("http://"+addr+"/feishu/event",json.dumps({"type":"url_verification","token":token,"challenge":"ok"}).encode(),{"Content-Type":"application/json"})
                ok=json.load(opener.open(handshake,timeout=1)).get("challenge")=="ok"
                if ok and "life 已接线" in (home/"session.log").read_text(encoding="utf8",errors="replace"):
                    record.update(transport="Feishu constructor set to numeric loopback; Life enabled, interval=1min; no user chat",life_wired=True)
                    return
            else:
                opener.open("http://"+addr+"/healthz",timeout=1).read()
                return
        except OSError:pass
        time.sleep(.12)
    raise RuntimeError("healthz failed")


def chat(text):
    req=Request("http://"+addr+"/v1/chat",json.dumps({"session":"resident","message":text}).encode(),
                {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
    return json.load(opener.open(req,timeout=45))["reply"]


def metrics():
    procs=[psutil.Process(app.pid)]
    root=psutil.Process(int((data/"postmaster.pid").read_text().splitlines()[0]))
    procs += [root]+root.children(recursive=True)
    rss=0
    cpu={}
    affinity=set(record["cpu_affinity"])
    observed=True
    for p in procs:
        try:
            rss+=p.memory_info().rss
            t=p.cpu_times()
            cpu[(p.pid,p.create_time())]=t.system+t.user
            if args.cores and not set(p.cpu_affinity()).issubset(affinity):
                p.cpu_affinity(sorted(affinity))
                observed=observed and set(p.cpu_affinity()).issubset(affinity)
        except psutil.NoSuchProcess:
            pass
    record["affinity_verified"]=record.get("affinity_verified",True) and observed
    return rss/(1024**2),cpu


def observe():
    begin=time.monotonic()
    end=begin+duration
    previous=begin
    cpu_before=metrics()[1]
    memory=[]
    idle=[]
    count=0
    action=0
    next_chat=0
    if args.mode!="idle":
        assert "已在当前会话" in chat("/记住 复测识别码紫云板")
    else:next_chat=float("inf")
    report(status="observing",application_pid=app.pid,postgres_port=pg_port)
    with (out/"samples.csv").open("w",encoding="utf8",newline="") as f:
        writer=csv.writer(f)
        writer.writerow(["seconds","combined_rss_mib","cpu_single_core_percent","generation_requests","activity"])
        while True:
            now=time.monotonic()
            elapsed=now-begin
            if (out/"STOP").exists():
                report(status="stopped")
                return
            if now-previous>args.interval*2.5:
                record["gaps"]+=1
            if app.poll() is not None:
                raise RuntimeError("unexpected application exit")
            rss,cpu=metrics()
            pct=sum(max(0,t-cpu_before.get(pid,t)) for pid,t in cpu.items())*100/max(now-previous,.1)
            if args.mode=="idle" and LocalOnly.attempts:raise RuntimeError("idle unexpectedly called provider")
            cpu_before,previous=cpu,now
            memory.append((elapsed,rss))
            activity="idle"
            if elapsed>=next_chat and now<end:
                if args.mode=="fault":
                    phase=action%4
                    if phase==1:
                        model.offline=True
                        try:
                            reply=chat("请核对票号 HC43210")
                            if "HC43210" in reply:
                                raise RuntimeError("fabricated successful reply")
                        except OSError:
                            pass
                        finally:
                            model.offline=False
                        record["model_outages"]+=1
                        activity="model_error"
                    elif phase==2:
                        db(False)
                        try:
                            chat("/记忆")
                            raise RuntimeError("database outage not surfaced")
                        except OSError:
                            pass
                        finally:
                            db(True)
                        activity="postgres_restart"
                    elif phase==3:
                        start()
                        activity="app_restart"
                    if "紫云板" not in chat("/记忆"):
                        raise RuntimeError("lost memory after recovery")
                    if phase:
                        record["recoveries"]+=1
                    next_chat=elapsed+max(10,min(300,duration/8))
                    action+=1
                else:
                    activity="load"
                    next_chat=elapsed+60
                reply=chat("请核对票号 HC11357")
                if "HC11357" not in reply:
                    raise RuntimeError("invalid echo")
                count+=1
            elif elapsed>1:
                idle.append(pct)
            writer.writerow([round(elapsed,2),round(rss,2),round(pct,3),LocalOnly.attempts,activity])
            f.flush()
            report(elapsed_seconds=int(elapsed),samples=len(memory),turns=count,
                   application_pid=app.pid,generation_requests=LocalOnly.attempts,mean_idle_cpu=round(mean(idle),3) if idle else None,rss_mib=round(rss,2))
            if now>=end:
                break
            time.sleep(max(0,min(end,now+args.interval)-time.monotonic()))
    width=min(3600,duration/2)
    initial=median(x for t,x in memory if t<width)
    final=median(x for t,x in memory if t>=duration-width)
    if args.mode=="idle":
        events=int(sp.check_output(["psql","-X","-At","-d","postgres","-c","select count(*) from cognitive_events"],env=env,cwd=home))
        if events or LocalOnly.attempts or not LocalOnly.auth:raise RuntimeError("idle activity")
        record.update(cognitive_events=events,fixture_handshakes=LocalOnly.auth)
    report(status="completed",first_hour_median=round(initial,2),last_hour_median=round(final,2),rss_p95_mib=round(sorted(x for _,x in memory)[ceil(len(memory)*.95)-1],2),
           rss_growth_percent=round(100*(final/initial-1),2),
           idle_cpu_percent=round(mean(idle),3) if idle else None,
           qualification="local fixture; summed working sets; logical CPU affinity, host RAM not constrained; real device still pending")


try:
    with tempfile.TemporaryDirectory(prefix="hc-observe-") as folder,ThreadingHTTPServer(("127.0.0.1",0),LocalOnly) as model:
        home=Path(folder)
        data=home/"pg"
        key=home/"init"
        key.write_text(password+"\n",encoding="ascii")
        env.update(HOME=folder,USERPROFILE=folder,PGHOST="127.0.0.1",PGPORT=str(pg_port),PGUSER="hc",PGPASSWORD=password,
                   DATABASE_URL=f"postgres://hc:{password}@127.0.0.1:{pg_port}/postgres",
                   YQ_API_TOKEN=token,YQ_LLM_API_KEY="fixture",YQ_LLM_MODEL="fixture",
                   YQ_LLM_BASE_URL=f"http://127.0.0.1:{model.server_port}/v1",
                   NO_PROXY="127.0.0.1,localhost",YQ_USAGE_ENABLED="false",YQ_LIFE_ENABLED="false")
        command("initdb","-D",str(data),"-U","hc","-A","scram-sha-256",f"--pwfile={key}","-E","UTF8","--locale=C")
        key.unlink()
        threading.Thread(target=model.serve_forever,daemon=True).start()
        try:
            db(True)
            if args.mode=="idle":
                env.update(YQ_LIFE_ENABLED="true",YQ_LIFE_INTERVAL_MIN="1",RC2_LAB_PORT=str(model.server_port),
                   YQ_FEISHU_APP_ID="cli_local",YQ_FEISHU_APP_SECRET="local-test",YQ_FEISHU_VERIFICATION_TOKEN=token)
            command(str(binary),"migrate")
            start()
            observe()
        finally:
            if app is not None and app.poll() is None:
                app.terminate()
                app.wait(timeout=15)
            if pg_running:
                db(False)
            model.shutdown()
except Exception as error:
    report(status="failed",failures=1,error=type(error).__name__)
    raise
finally:
    (out/"exit.txt").write_text("0" if record.get("status")=="completed" else "1",encoding="ascii")
