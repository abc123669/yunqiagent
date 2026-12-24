"""Run isolated database cases from local cargo artifacts. Only for a disposable localhost cluster."""
import json
import os
from pathlib import Path
import re
import subprocess as sp
import sys
import uuid

env = os.environ.copy()
if env.get("PGHOST") != "127.0.0.1" or not env.get("HC_DISPOSABLE") == "yes":
    raise SystemExit("Requires PGHOST=127.0.0.1 and HC_DISPOSABLE=yes")
port = int(env["PGPORT"])
user = env["PGUSER"]
pw = env["PGPASSWORD"]
if not re.fullmatch("[A-Za-z0-9_]+",user) or not re.fullmatch("[A-Za-z0-9_-]+",pw):
    raise SystemExit("Use a disposable role with a URL-safe password")
out = Path(sys.argv[1])
out.mkdir(exist_ok=True)
built = sp.check_output(["cargo","test","--locked","--workspace","--no-run","--message-format=json"])
db_cases=set()
for source in Path("crates").rglob("*.rs"):
    code=source.read_text(encoding="utf8")
    db_cases.update(re.findall(r'(?s)#\[ignore\s*=\s*"[^"]*YQ_TEST_DATABASE_URL[^"]*"\]\s*(?:#\[[^\]]+\]\s*)*(?:async\s+)?fn\s+(\w+)',code))
results = []
for line in built.splitlines():
    build = json.loads(line)
    if not build.get("executable") or not build.get("profile",{}).get("test"):
        continue
    binary=build["executable"]
    cases=sp.check_output([binary,"--ignored","--list"]).decode("utf8")
    for entry in cases.splitlines():
        if not entry.endswith(": test"):
            continue
        name=entry.split(": test")[0]
        # Only run ignored cases explicitly documented as local database tests.
        if name.split("::")[-1] not in db_cases:
            continue
        if len(sys.argv)>2 and not re.search(sys.argv[2],name):
            continue
        db="hc_case_"+uuid.uuid4().hex
        role="yq_test" if name=="stage3_resident_attention_soak" else user
        sp.run(["createdb","-O",role,db],check=True)
        try:
            if role!=user:
                sp.run(["psql","-X","-d",db,"-v","ON_ERROR_STOP=1","-c","CREATE EXTENSION vector"],check=True)
            url=f"postgres://{role}:{pw}@127.0.0.1:{port}/{db}"
            test_env=dict(env,YQ_TEST_DATABASE_URL=url,DATABASE_URL=url)
            child=sp.run([binary,"--ignored","--exact",name,"--test-threads=1"],env=test_env,
                         stdout=sp.PIPE,stderr=sp.STDOUT,timeout=150)
            log=child.stdout.decode("utf8",errors="replace").replace(pw,"[redacted]")
            ok=child.returncode==0 and "1 passed" in log
            if not ok:
                (out/(name.replace(":","_")+".log")).write_text(log,encoding="utf8")
            results.append({"test":name,"passed":ok})
            print("ok" if ok else "FAILED",name,flush=True)
            (out/"results.json").write_text(json.dumps(results,indent=2),encoding="utf8")
        finally:
            sp.run(["dropdb","--force",db],check=True)
if not results or not all(r["passed"] for r in results):
    sys.exit(1)
