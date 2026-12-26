"""Run explicit opt-in offline database tests, each in its own fresh DB."""
import subprocess as sp,sys,os,json,re
from pathlib import Path
from rc2_lab import fresh_database,save
def main(exe,out):
    names=sp.check_output([exe,"--ignored","--list"]).decode().splitlines()
    results={}
    for line in names:
        if not line.endswith(": test"):continue
        test=line[:-6]
        if not test.startswith(("continuity::","feishu::","private::","followup::","photos::","doctor::","state::","handoff::","cache::","embedding::","temporal::","quotes::","qq_turn::","delivery::","rc2_upgrade_is_atomic_","homecoming_upgrade_preserves_","version_011_upgrades_")):continue
        with fresh_database() as (_,url):
            env={k:v for k,v in os.environ.items() if not k.upper().startswith(("YQ_","YUNQI_","DATABASE_URL","OPENAI_"))}
            env.update(YQ_TEST_DATABASE_URL=url)
            p=sp.run([exe,"--ignored","--exact",test,"--test-threads=1"],env=env,capture_output=True,timeout=150)
            results[test]=p.returncode==0
            print(test,p.returncode,flush=True)
            if p.returncode:print((p.stdout+p.stderr).decode(errors="replace").replace(url,"[db]").replace(env["PGPASSWORD"],"[redacted]")[-1800:],flush=True)
            save(out,results)
    assert results and all(results.values())
if __name__=="__main__":main(*sys.argv[1:])
