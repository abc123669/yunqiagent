"""Discover ignored integration tests from this exact Cargo manifest. One new PG per test.
Supply the output of cargo test --workspace --locked --no-run --message-format=json.
Run only against a disposable local cluster provisioned with pgvector.
"""
import json,os,subprocess as sp,sys,tempfile,time
from pathlib import Path
from rc2_lab import fresh_database,save

EXTERNAL=("windows_desktop_launcher_runs_real_headless_task_from_environment","live_health_round_trip")
def run(manifest,out):
    binaries=set()
    for line in Path(manifest).read_text("utf-8-sig").splitlines():
        if not line.startswith("{"):continue
        event=json.loads(line)
        if event.get("reason")=="compiler-artifact" and event["profile"].get("test") and event.get("executable"):
            binaries.add(event["executable"])
    assert binaries and os.environ["PGUSER"]=="yq_test"
    report=dict(binaries=len(binaries),skipped=[],results=[])
    for exe in sorted(binaries):
        listing=sp.check_output([exe,"--ignored","--list"],timeout=50).decode()
        for line in listing.splitlines():
            if not line.endswith(": test"):continue
            test=line[:-6]
            if test.endswith(EXTERNAL):
                report["skipped"].append(test)
                continue
            with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp:
                db.execute("CREATE EXTENSION IF NOT EXISTS vector")
                env={k:v for k,v in os.environ.items() if k.upper() in ("PATH","SYSTEMROOT","WINDIR","TEMP","TMP","PATHEXT","COMSPEC","SYSTEMDRIVE")}
                env.update(YQ_TEST_DATABASE_URL=url,HOME=tmp,USERPROFILE=tmp,YQ_SOAK_SECONDS="15",HC_IDLE_SECONDS="65",NO_PROXY="*")
                t=time.monotonic()
                try:
                    p=sp.run([exe,"--ignored","--exact",test,"--test-threads=1"],env=env,capture_output=True,timeout=180)
                    ok=p.returncode==0 and b"1 passed;" in p.stdout
                    if not ok:print((p.stdout+p.stderr).decode(errors="replace").replace(url,"[db]").replace(os.environ["PGPASSWORD"],"[redacted]")[-1200:],flush=True)
                except sp.TimeoutExpired:ok=False
                report["results"].append(dict(binary=Path(exe).name,test=test,ok=ok,seconds=round(time.monotonic()-t,2)))
                save(out,report)
                print(len(report["results"]),test,ok,flush=True)
    save(out,report)
    assert report["results"] and all(row["ok"] for row in report["results"])
if __name__=="__main__":run(*sys.argv[1:])
