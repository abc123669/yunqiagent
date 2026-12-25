"""Post-freeze diagnostic only. Do not replace, score, or modify the first held-out answers."""
import json,sys,copy
from pathlib import Path
from rc2_lab import infer,save

def run(file,destination):
    if Path(destination).exists():raise ValueError("use a fresh output path")
    data=json.loads(Path(file).read_text(encoding="utf8"))
    report={"purpose":"post-freeze prompt ablation, no change to runtime or original answers","runs":[]}
    for item in data["rows"]:
        if item["id"] not in ("P02","P11"):continue
        sample=item["turn"]["calls"][-1]
        original=sample["messages"]
        for variant in ("unchanged","without_repeated_user","without_timeline","only_source_and_question"):
            messages=copy.deepcopy(original)
            if variant=="without_repeated_user":
                messages=[m for m in messages[:-1] if m["role"]!="user"]+[messages[-1]]
            if variant=="without_timeline":
                messages=[m for m in messages if not (m["role"]=="system" and "回读到的同一会话片段" in m["content"])]
            if variant=="only_source_and_question":
                messages=[messages[0]]+[m for m in messages[1:] if m["role"]=="user"]
            msg,metrics=infer({"messages":messages},data["model"])
            row=dict(id=item["id"],variant=variant,answer=msg["content"],metrics=metrics)
            report["runs"].append(row);save(destination,report)
            print(item["id"],variant,msg["content"][:110],flush=True)
if __name__=="__main__":run(*sys.argv[1:])
