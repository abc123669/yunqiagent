"""Check migration 046 against unchanged 035 in a disposable database."""
import json,random,sys,time,subprocess as sp,tempfile,os
from pathlib import Path
from rc2_lab import fresh_database,save
def run(exe,out):
    base=Path(__file__).resolve().parents[1]/"crates/yq-db/migrations"
    old=(base/"035_context_sources.sql").read_text("utf8").split("CREATE INDEX")[0]
    old=old.replace("CREATE FUNCTION yq_context_terms", "CREATE FUNCTION pg_temp.old_terms")
    rng=random.Random(1994)
    cases=[None,"","字","💧","\n","Ａ Ｂ","a\r\nb","AİéΔЖ\u3000乙😀",'{"a":null}',"\u200d🍂🧩"]
    chars="中文ABabc123/。!?\n\t\r \u3000\u00a0é😀❤\ufe0f\u200d"
    cases.extend("".join(rng.choice(chars) for _ in range(rng.randrange(56))) for i in range(500))
    with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp:
        env=dict(os.environ,HOME=tmp,USERPROFILE=tmp,DATABASE_URL=url)
        sp.run([str(Path(exe).resolve()),"migrate"],cwd=tmp,env=env,check=True,capture_output=True)
        db.execute(old)
        counts=db.execute("select count(*),count(*) filter (where pg_temp.old_terms(x) is distinct from yq_context_terms(x)) from unnest(%s::text[]) AS t(x)",(cases,)).fetchone()
        result=dict(cases=counts[0],mismatch=counts[1],timings=[])
        assert counts[1]==0
        for size in (256,1024,4000,8194):
            text=("乙"*size if size==4000 else "".join(rng.choice(chars) for _ in range(size)))
            durations={}
            values=[]
            for func in ("yq_context_terms","pg_temp.old_terms"):
                start=time.perf_counter()
                keys=db.execute(f"select {func}(%s)",(text,)).fetchone()[0]
                durations[func]=round(1000*(time.perf_counter()-start),3)
                values.append(keys)
            assert values[0]==values[1]
            result["timings"].append(dict(chars=size,matches=True,terms=len(values[0]),ms=durations))
            save(out,result)
            print(result["timings"][-1],flush=True)
if __name__=="__main__":run(*sys.argv[1:])
