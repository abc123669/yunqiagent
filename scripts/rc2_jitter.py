"""Split RC1-style nonstreaming latency into ingress, actual Python timer wait and return.
ABBA order with both 12 ms and zero service delay. Run away from compilation and real inference."""
import json,os,sys,time
from pathlib import Path
from types import SimpleNamespace
import homecoming_loopback as hc
from rc2_lab import fresh_database,save
from rc2_perf import quant

actual=[]
class Clock:
    perf_counter=staticmethod(time.perf_counter)
    ms=12
    @staticmethod
    def sleep(n):
        if n!=.012:return time.sleep(n)
        start=time.perf_counter()
        if Clock.ms:time.sleep(Clock.ms/1000)
        actual.append((time.perf_counter()-start)*1000)

def run(old,new,dst):
    hc.time=Clock
    path=Path(dst);path.mkdir(parents=True,exist_ok=False)
    allrows=[]
    summary=[]
    for index,(v,delay) in enumerate([("RC1",12),("RC2",12),("RC2",0),("RC1",0),("RC1",0),("RC2",0),("RC2",12),("RC1",12)]):
        binary=old if v=="RC1" else new
        actual.clear();hc.calls.clear();hc.contexts.clear()
        Clock.ms=delay
        file=path/f"block-{index+1}.json"
        hc.args=SimpleNamespace(binary=Path(binary),rounds=100,memory=False,output=file)
        with fresh_database() as (_,url):
            os.environ["YQ_TEST_DATABASE_URL"]=url
            hc.run()
        result=json.loads(file.read_text(encoding="utf8"))
        assert result["summary"]["one_call"]==100 and len(actual)==105
        for i,row in enumerate(result["rows"]):
            row.update(version=v,block=index+1,delay_ms=delay,actual_sleep=round(actual[i+5],3),
                before_sleep=round(row["fixture_first_ms"]-actual[i+5],3),
                return_path=round(row["ms"]-row["fixture_first_ms"],3))
            allrows.append(row)
        result["summary"]["model"]=f"local fixture, {delay}ms"
        result["summary"]["stages"]={field:quant(r[field] for r in result["rows"]) for field in ("ms","actual_sleep","before_sleep","return_path")}
        save(file,result);summary.append(dict(block=index+1,version=v,delay=delay,**result["summary"]))
        save(path/"blocks.json",summary)
    merged={}
    for v in ["RC1","RC2"]:
        for d in [0,12]:
            rows=[r for r in allrows if r["version"]==v and r["delay_ms"]==d]
            merged[f"{v}-{d}ms"]=dict(n=len(rows),valid=sum(r["valid"] for r in rows),
                foreign_prompt=sum(r["foreign_prompt"] for r in rows),
                **{field:quant(r[field] for r in rows) for field in ("ms","actual_sleep","before_sleep","return_path","request_chars")})
    save(path/"aggregate.json",merged)
if __name__=="__main__":run(*sys.argv[1:])
