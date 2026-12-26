"""Replay only synthetic wire captures against an already installed model on loopback.
No tool execution, provider credential, remote download or routing changes."""
from urllib.request import Request, build_opener, ProxyHandler
from pathlib import Path
import argparse, json, time

p=argparse.ArgumentParser()
p.add_argument("baseline",type=Path)
p.add_argument("candidate",type=Path)
p.add_argument("out",type=Path)
p.add_argument("--port",type=int,default=51942)
p.add_argument("--model",default="rafw007/qwen35-claude-coder:4b")
p.add_argument("--only",choices=["base","candidate"])
p.add_argument("--cases",default="2,3,0,1,4")
args=p.parse_args()
opener=build_opener(ProxyHandler({}))
base=f"http://127.0.0.1:{args.port}"
assert args.model in {m["name"] for m in json.load(opener.open(base+"/api/tags",timeout=5))["models"]}
samples=[json.loads(path.read_text(encoding="utf8")) for path in (args.baseline,args.candidate)]
assert not args.out.exists()
with args.out.open("x",encoding="utf-8") as out:
    for pos,case in enumerate(map(int,args.cases.split(","))):
        for index in [pos%2,1-pos%2]:
            if args.only and args.only!=["base","candidate"][index]:
                continue
            capture=samples[index][case]
            req={"model":args.model,"messages":capture["messages"],"tools":capture["tools"],
                "stream":False,"options":{"temperature":0,"seed":2718,"num_predict":384,"num_ctx":12288,"num_thread":4,"num_gpu":0}}
            t=time.perf_counter()
            row={"case":case,"build":["base","candidate"][index],"model":args.model}
            try:
                data=json.load(opener.open(Request(base+"/api/chat",json.dumps(req).encode(),
                    {"Content-Type":"application/json"}),timeout=900))
                msg=data["message"]
                row.update(answer=msg.get("content",""),tools=[c.get("function",{}).get("name") for c in msg.get("tool_calls",[])],
                    input_tokens=data.get("prompt_eval_count"),output_tokens=data.get("eval_count"),
                    load_ns=data.get("load_duration"),finish=data.get("done_reason"))
            except Exception as e:
                row["error"]=type(e).__name__
            row["elapsed_s"]=round(time.perf_counter()-t,2)
            print(json.dumps(row,ensure_ascii=False),file=out,flush=True)
            if row.get("error"): raise SystemExit("local model failed")
