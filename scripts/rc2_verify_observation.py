"""Recalculate long-run figures from the sample file; no changes to the application or DB."""
from datetime import datetime,timezone
from pathlib import Path
from statistics import median,mean
from math import ceil
import json,csv,sys,hashlib

def verify(directory,binary=None):
    root=Path(directory)
    d=json.loads((root/"status.json").read_text(encoding="utf8"))
    result={k:d.get(k) for k in ("mode","revision","status","binary_sha256","started","updated","elapsed_seconds","planned_seconds","samples","gaps","failures","recoveries","model_outages","generation_requests","cpu_affinity","host_ram_mib","transport")}
    if binary:
        result["hash_matches"]=hashlib.sha256(Path(binary).read_bytes()).hexdigest()==d["binary_sha256"]
    result["exit"]=int((root/"exit.txt").read_text().strip()) if (root/"exit.txt").exists() else None
    result["age_since_update_s"]=round((datetime.now(timezone.utc)-datetime.fromisoformat(d["updated"])).total_seconds())
    purpose=d["mode"]
    complete=d["status"]=="completed" and result["exit"]==0
    if not (root/"samples.csv").exists():
        result["qualified"]=False
        return result
    with (root/"samples.csv").open(encoding="utf8",newline="") as f:
        rows=list(csv.DictReader(f))
    n=min(d.get("samples",0),len(rows))
    if n<2:
        result["qualified"]=False
        return result
    rows=rows[:n]
    t=[float(r["seconds"]) for r in rows]
    gap=max(b-a for a,b in zip(t,t[1:]))
    rss=[float(r["combined_rss_mib"]) for r in rows]
    p95=sorted(rss)[ceil(.95*n)-1]
    idle=[float(r["cpu_single_core_percent"]) for r in rows if r["activity"]=="idle" and float(r["seconds"])>1]
    avg_cpu=mean(idle) if idle else None
    full_hours=t[-1]>=7200
    first=[i for i,x in enumerate(t) if x<3600]
    last=[i for i,x in enumerate(t) if x>=t[-1]-3600]
    med=lambda ids:median(rss[i] for i in ids)
    activity=lambda ids:sum(rows[i]["activity"]=="load" for i in ids)
    growth=100*(med(last)/med(first)-1) if full_hours else None
    periods=[b-a for a,b in zip(t,t[1:]) if b>a]
    expected=median(periods) if periods else 0
    coherent=bool(expected and gap<=expected*2.5 and d["gaps"]==0 and d["failures"]==0 and len(rows)==d["samples"] and all(a<b for a,b in zip(t,t[1:])))
    if complete:coherent=coherent and t[-1]>=d["planned_seconds"]-.1
    correct_duration=d["planned_seconds"]>=(86400 if purpose=="residence" else 7200)
    result.update(observed_seconds=t[-1],samples_read=n,max_gap_s=round(gap,3),nominal_step_s=expected,coherent=coherent,
        rss_p95_mib=p95,idle_cpu_single_core_pct=round(avg_cpu,4) if avg_cpu is not None else None,idle_samples=len(idle),
        first_hour_rss_median_mib=round(med(first),3) if t[-1]>3600 else None,
        latest_hour_rss_median_mib=round(med(last),3) if full_hours else None,
        first_hour_loads=activity(first) if full_hours else None,latest_hour_loads=activity(last) if full_hours else None,
        growth_pct=round(growth,3) if growth is not None else None,reported_generations=int(rows[-1]["generation_requests"]))
    if purpose=="idle":
        specific=d.get("life_wired") and d.get("cognitive_events")==0 and max(int(r["generation_requests"]) for r in rows)==0
    elif purpose=="fault":
        events=set(r["activity"] for r in rows)
        specific=events.issuperset(["model_error","postgres_restart","app_restart"]) and d["recoveries"]>=3 and d["model_outages"]>0
    else:
        specific=bool(full_hours and min(activity(first),activity(last))>=55 and abs(activity(last)-activity(first))<=1 and growth<=15 and d["generation_requests"]==d["turns"])
    result["qualified"]=bool(complete and coherent and correct_duration and specific and p95<=1024 and avg_cpu is not None and avg_cpu<5 and result.get("hash_matches",True))
    return result
if __name__=="__main__":
    info=verify(*sys.argv[1:])
    print(json.dumps(info,indent=2,ensure_ascii=False))
    if not info["qualified"]:sys.exit(2 if info["status"] in ["starting","observing"] else 1)
