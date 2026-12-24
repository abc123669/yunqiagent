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

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary",type=Path)
parser.add_argument("out",type=Path)
parser.add_argument("--mode",choices=["residence","fault","idle"],required=True)
parser.add_argument("--seconds",type=int)
parser.add_argument("--interval",type=int,default=30)
args=parser.parse_args()
duration=args.seconds or (86400 if args.mode=="residence" else 7200)
if duration<60 or not 5<=args.interval<=60:
    raise SystemExit("minimum duration 60s, interval 5–60s")
binary=args.binary.resolve(strict=True)
out=args.out.resolve()
out.mkdir(parents=True,exist_ok=False)
password=secrets.token_hex(32)
token=secrets.token_hex(24)
env={k:v for k,v in os.environ.items() if not k.upper().startswith(("PG","YQ_","YUNQI_","OPENAI_","DATABASE_URL"))}


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        return s.getsockname()[1]


def report(**values):
    record.update(values,updated=datetime.now(timezone.utc).isoformat())
    tmp=out/"status.tmp"
    tmp.write_text(json.dumps(record,indent=2),encoding="utf8")
    tmp.replace(out/"status.json")


record=dict(mode=args.mode,planned_seconds=duration,started=datetime.now(timezone.utc).isoformat(),
            pid=os.getpid(),binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
            transport="loopback serve-api + local fixture model; no remote delivery",
            status="starting",failures=0,gaps=0,model_outages=0,recoveries=0)
report()
pg_port=port()
api_port=port()
addr=f"127.0.0.1:{api_port}"
pg_running=False
app=None


def command(*cmd):
    sp.run(cmd,cwd=home,env=env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL,check=True,timeout=90)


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
    app=sp.Popen([str(binary),"serve-api","--bind",addr],env=env,cwd=home,
                 stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
    for _ in range(100):
        if app.poll() is not None:
            raise RuntimeError("serve-api stopped")
        try:
            opener.open("http://"+addr+"/healthz",timeout=1).read()
            return
        except OSError:
            time.sleep(.1)
    raise RuntimeError("healthz failed")


def chat(text):
    req=Request("http://"+addr+"/v1/chat",json.dumps({"session":"resident","message":text}).encode(),
                {"Authorization":"Bearer "+token,"Content-Type":"application/json"})
    return json.load(opener.open(req,timeout=45))["reply"]


def metrics():
    procs=[psutil.Process(app.pid)]
    root=psutil.Process(int((data/"postmaster.pid").read_text().splitlines()[0]))
    procs += [root]+root.children(recursive=True)
    rss=cpu=0
    for p in procs:
        try:
            rss+=p.memory_info().rss
            t=p.cpu_times()
            cpu+=t.system+t.user
        except psutil.NoSuchProcess:
            pass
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
    assert "已在当前会话" in chat("/记住 复测识别码紫云板")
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
            pct=max(0,cpu-cpu_before)*100/max(now-previous,.1)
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
            writer.writerow([round(elapsed,2),round(rss,2),round(pct,3),len(calls),activity])
            f.flush()
            report(elapsed_seconds=int(elapsed),samples=len(memory),turns=count,
                   application_pid=app.pid,generation_requests=len(calls),rss_mib=round(rss,2))
            if now>=end:
                break
            time.sleep(max(0,min(end,now+args.interval)-time.monotonic()))
    width=min(3600,duration/2)
    initial=median(x for t,x in memory if t<width)
    final=median(x for t,x in memory if t>=duration-width)
    report(status="completed",rss_p95_mib=round(sorted(x for _,x in memory)[ceil(len(memory)*.95)-1],2),
           rss_growth_percent=round(100*(final/initial-1),2),
           idle_cpu_percent=round(mean(idle),3) if idle else None,
           qualification="requires manual review of gaps, CPU sampling and environment")


try:
    with tempfile.TemporaryDirectory(prefix="hc-observe-") as folder,ThreadingHTTPServer(("127.0.0.1",0),FakeModel) as model:
        home=Path(folder)
        data=home/"pg"
        key=home/"init"
        key.write_text(password+"\n",encoding="ascii")
        env.update(HOME=folder,PGHOST="127.0.0.1",PGPORT=str(pg_port),PGUSER="hc",PGPASSWORD=password,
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
                env.update(HC_IDLE_SECONDS=str(duration),YQ_TEST_DATABASE_URL=env["DATABASE_URL"])
                record["transport"]="real LifeLoop with scripted HTTP model counter, disposable PG"
                report(status="observing",postgres_port=pg_port)
                then=time.monotonic()
                with (out/"test.log").open("wb") as log:
                    app=sp.Popen([str(binary),"--ignored","--exact","tests::homecoming_idle_scheduler_never_generates","--nocapture"],cwd=home,env=env,stdout=log,stderr=sp.STDOUT)
                    while app.poll() is None:
                        if (out/"STOP").exists():
                            report(status="stopped")
                            break
                        report(elapsed_seconds=int(time.monotonic()-then),application_pid=app.pid)
                        try:
                            app.wait(timeout=60)
                        except sp.TimeoutExpired:
                            continue
                if record["status"]!="stopped":
                    if app.returncode or "1 passed" not in (out/"test.log").read_text(encoding="utf8",errors="replace"):
                        raise RuntimeError("idle scheduler test failed")
                    report(status="completed",elapsed_seconds=int(time.monotonic()-then),generation_requests=0)
            else:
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
