"""Paired Feishu latency run. All data is synthetic. Keep failures and warmups in the JSON."""
from rc2_lab import Lab,PairedInputs,NOW,MODEL,OPTIONS,save,sid
from pathlib import Path
import sys,math,statistics,hashlib,os,re
def quant(v):
    vals=sorted(x for x in v if x is not None)
    return {k:round(vals[math.ceil(p*len(vals))-1],2) if vals else None for k,p in [("p50",.50),("p95",.95)]}

def summarize(rows):
    summary={}
    for version in ("RC1","RC2"):
        tests=[r for r in rows if r["version"]==version and r["kind"]=="chat"]
        waits=[r for r in rows if r["version"]==version and r["kind"]=="silence"]
        result=dict(count=len(tests),success=sum(r["ok"] for r in tests),missing=sum(not r["sent"] for r in tests),
            silent_in_chat=sum(r["state"] in ("model_silence","closed","explicit_silence") for r in tests),
            single_generation=sum(r["front_calls"]==1 and r["ok"] for r in tests),
            separate_silence=dict(count=len(waits),no_bubble=sum(not r["sent"] for r in waits),model_calls=sum(r["front_calls"] for r in waits)))
        for field in ("first_valid_ms","last_ack_ms","settled_ms","round_observed_ms","to_model_ms","inference_ms","after_model_ms",
                      "prompt_tokens","output_tokens","model_prefill_ms","model_decode_ms","model_load_ms","memory_ms","timeline_ms"):
            result[field]=quant(r[field] for r in tests)
        summary[version]=result
    def change(field,kind):
        old,new=(summary[v][field][kind] for v in ("RC1","RC2"))
        return None if new is None or not old else round(100*(new/old-1),2)
    summary["delta_pct"]={f:{k:change(f,k) for k in ["p50","p95"]} for f in ("first_valid_ms","last_ack_ms","settled_ms","round_observed_ms","prompt_tokens")}
    return summary
def run(old,new,out):
    f=Path(__file__).with_name("rc2_perf.txt")
    texts=[s for s in f.read_text(encoding="utf8").splitlines() if s]
    assert len(texts)==len(set(texts))==100
    channels=[f"oc_chat{i}" for i in range(len(texts))]+["oc_warm"]+[f"oc_quiet{i}" for i in range(6)]
    out=Path(out)
    if out.exists():raise ValueError("use a fresh output path")
    rows=[]
    data=dict(model=MODEL,options=OPTIONS,corpus_sha256=hashlib.sha256(f.read_bytes()).hexdigest(),rows=rows,
        method="10 paired blocks alternating AB then BA; 2 warm-ups per block and side. Fresh chat per item. Same user text, timing, history and source data. No external tools. Life disabled.",
        limits="Local Ollama, fake Feishu receipt, no physical client. Provider reports prompt and completion tokens, not cached token count. Non-streaming.",
        history=[[1,"user","最近喜欢在路上看点有意思的小事。"],[1,"assistant","好啊，遇到好玩的随时说。"]])
    with Lab(old,allow=channels) as a, Lab(new,allow=channels) as b:
        a.paired=b.paired=PairedInputs()
        data["revisions"]={"RC1":a.revision,"RC2":b.revision}
        for l in [a,b]:
            l.env.update(RUST_LOG="warn,rc2_timings=info")
            l.boot()
            for chat in channels[:100]:l.seed(chat,data["history"])
            for n in range(6):
                l.seed(f"oc_quiet{n}",[(0,"user","我先睡觉。"),(0,"assistant","晚安，好梦。")])
        def sample(l,key,i,kind,text,block):
            chat=channels[i] if kind=="chat" else ("oc_warm" if kind=="warm" else f"oc_quiet{i}")
            pos=(l.tmp/"log").stat().st_size
            l.case_key=(kind,block,i)
            turn=l.ask(chat,text)
            mid="om_"+str(l.count)
            elapsed_ms=l.one("select (extract(epoch from (changed_at-received_at))*1000)::float8 from feishu_inbox where message_id=%s",mid)
            calls=turn["calls"]
            visible=[s for s in turn["sent"] if s["ack"] and s["text"].strip()]
            metrics=[c.get("metrics",{}) for c in calls]
            ok=bool(visible and turn["state"]=="accepted" and not any(c.get("error") for c in calls))
            def metric(field,scale=1):
                vals=[m.get(field) for m in metrics]
                return round(sum(vals)/scale,3) if vals and all(x is not None for x in vals) else None
            with (l.tmp/"log").open("rb") as log:
                log.seek(pos)
                entry=re.sub(r"\x1b\[[\d;]*m","",log.read().decode("utf8","replace"))
            def timing(k):
                m=re.search(k+r"=([0-9.]+(?:e[-+]\d+)?)",entry)
                return round(float(m.group(1)),4) if m else None
            r=dict(version=key,kind=kind,index=i,block=block,input=text,front_calls=len(calls),ok=ok,state=turn["state"],sent=visible,
                   first_valid_ms=visible[0]["ms"] if ok else None,last_ack_ms=visible[-1]["ms"] if visible else None,
                   settled_ms=round(elapsed_ms,3),round_observed_ms=turn["elapsed_ms"],
                   to_model_ms=calls[0]["start_ms"] if calls else None,
                   inference_ms=round(sum(c["end_ms"]-c["start_ms"] for c in calls),3) if calls else None,
                   after_model_ms=round(visible[-1]["ms"]-calls[-1]["end_ms"],3) if visible and calls else None,
                   prompt_tokens=metric("prompt_eval_count"),output_tokens=metric("eval_count"),
                   model_prefill_ms=metric("prompt_eval_duration",1e6),model_decode_ms=metric("eval_duration",1e6),
                   model_load_ms=metric("load_duration",1e6),cache_tokens=None,memory_ms=timing("memory_ms"),timeline_ms=timing("timeline_ms"),
                   finish=[m.get("done_reason") for m in metrics],client_visible=None,
                   provider_tools=[t.get("function",{}).get("name") for c in calls for t in c.get("reply",{}).get("tool_calls",[])])
            rows.append(r)
        for block in range(10):
            for label,l in ([("RC1",a),("RC2",b)] if block%2==0 else [("RC2",b),("RC1",a)]):
                for n in range(2):sample(l,label,n,"warm","只回复一个“好”",block)
                for i in range(block*10,block*10+10):
                    sample(l,label,i,"chat",texts[i],block)
                data["summary"]=summarize(rows)
                save(out,data)
                print(block,label,data["summary"][label]["count"],data["summary"][label]["settled_ms"],flush=True)
        for label,l in [("RC1",a),("RC2",b)]:
            for n,text in enumerate(["行","哈哈哈哈","好","先这样，不用回了","嗯嗯","收到，不用回复"]):
                sample(l,label,n,"silence",text,10)
        data["summary"]=summarize(rows)
        data["controls"]=a.paired.stats()
        data["accounting"]={label:dict(total_model_calls=len(l.calls),chat_calls=sum(r["front_calls"] for r in rows if r["version"]==label and r["kind"]=="chat"),
           other_than_turns=len(l.calls)-sum(r["front_calls"] for r in rows if r["version"]==label),embedding_calls=0,life_enabled=False,cache_usage=None)
           for label,l in [("RC1",a),("RC2",b)]}
        save(out,data)
if __name__=="__main__":run(*sys.argv[1:])
