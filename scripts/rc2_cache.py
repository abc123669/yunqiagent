"""Optional local runner accounting. Accept only a single-model, exclusive, serial trace.
No endpoint, chat content, raw log lines or credentials are retained in the exported JSON.
"""
from pathlib import Path
import re
import json
import sys
import statistics as stats
from rc2_lab import save
from rc2_perf import quant

def run(perf,log,start,out):
    with Path(log).open("rb") as f:
        f.seek(int(start))
        report=f.read().decode("utf8",errors="replace")
    events=[]
    for line in report.splitlines():
        match=re.search(r"\| task (\d+) \| new prompt, .*task\.n_tokens = (\d+)",line)
        if match:
            events.append(dict(task=int(match[1]),total=int(match[2])))
            continue
        if not events: continue
        v=events[-1]
        if f"| task {v['task']} |" not in line:continue
        match=re.search(r"cached n_tokens = (\d+)",line)
        if match:v.setdefault("start_cache",int(match[1]))
        match=re.search(r"prompt eval time =\s*([\d.]+) ms /\s*(\d+) tokens",line)
        if match:v.update(prefill=int(match[2]),ms=float(match[1]))
        match=re.search(r"\|\s+eval time =\s*[\d.]+ ms /\s*(\d+) tokens",line)
        if match:v.update(decoded=int(match[1]))
    data=json.loads(Path(perf).read_text(encoding="utf8"))
    if sum(r["front_calls"] for r in data["rows"])!=len(events):raise RuntimeError("missing or interleaved model calls; report cache unavailable")
    idx=0
    for item in data["rows"]:
        batch=events[idx:idx+item["front_calls"]]
        idx+=len(batch)
        for event in batch:
            event.update(kind=item['kind'],version=item["version"],index=item["index"],block=item["block"])
            event["saved_prefill"]=event["total"]-event["prefill"]
            if event["saved_prefill"]<0:raise RuntimeError("negative cache estimate")
        if batch and item["prompt_tokens"]!=sum(c["total"] for c in batch):
            raise RuntimeError("prompt counts mismatch; do not join tokens by guess")
    summary={}
    for version in ("RC1","RC2"):
        sample=[r for r in data["rows"] if r["kind"]=="chat" and r["version"]==version]
        chosen=[e for e in events if e["version"]==version and e["kind"]=="chat"]
        summary[version]=dict(calls=len(chosen),prompts=sum(e["total"] for e in chosen),
            evaluated=sum(e["prefill"] for e in chosen),cache_reused=sum(e["saved_prefill"] for e in chosen),
            explicit_runner_match=sum(e.get("start_cache")==e["saved_prefill"] for e in chosen),
            prefill_per_call=quant(e["prefill"] for e in chosen),reused_per_call=quant(e["saved_prefill"] for e in chosen),
            output=sum(r["output_tokens"] or 0 for r in sample),provider_cached_tokens_reported=False)
    save(out,dict(method="sum of total prompt minus actually evaluated prompt tokens, validated on sequential calls. This is local runner reuse, not a provider billing receipt.",summary=summary,calls=events))
    print(summary)
if __name__=="__main__":run(*sys.argv[1:])
