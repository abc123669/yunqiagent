"""Sealed answer checks. The metrics are evidence, never an automatic human rating."""
import json,sys,hashlib
from pathlib import Path
from rc2_lab import Lab,save,sid,MODEL,OPTIONS
def run(exe,dst,suite="rc2_holdout.json"):
    if Path(dst).exists():raise ValueError("use a new output path")
    f=Path(__file__).with_name(suite)
    items=json.loads(f.read_text(encoding="utf8"))
    assert len(items)==30 and len(set(c["id"] for c in items))==30
    rows=[]
    channels=["oc_"+c["id"] for c in items]+["oc_foreign"]
    with Lab(exe,allow=channels) as l:
        data=dict(rev=l.revision,model=MODEL,parameters=OPTIONS,corpus_sha256=hashlib.sha256(f.read_bytes()).hexdigest(),
            records="synthetic; all day offsets are replay",transport="real local SQL + webhook + Ollama + fixture Feishu",rows=rows)
        prep={}
        for c,who in zip(items,channels):
            sources=[]
            seeds=[]
            if "source" in c:
                seeds=[(c["days"],"user",c["source"])]
            for n in range(c.get("gap",0)):
                seeds.append((4,"user",f"随手存一条散步计数，第{n+1}段。"))
            for d,text in c.get("later",[]):seeds.append((d,"user",text))
            if seeds:l.seed(who,seeds)
            for field in ("remember","foreign","edit"):
                if field in c:
                    cmd="/记住 "+c[field] if field!="edit" else c[field]
                    r=l.ask("oc_foreign" if field=="foreign" else who,cmd)
                    sources.append(dict(action=field,state=r["state"],output=r["sent"]))
                    assert r["state"]=="accepted" and not r["calls"]
            prep[who]=sources
        l.boot()
        for c,who in zip(items,channels):
            result=l.ask(who,c["question"],True)
            prompts=[m for call in result["calls"] for m in call.get("messages",[])]
            inj="\n".join(m["content"] for m in prompts if m["role"]=="system")
            context="\n".join(m["content"] for m in prompts)
            final="\n".join(x["text"] for x in result["sent"] if x["ack"])
            evidence=l.one("SELECT tool_calls FROM sessions WHERE session_id=%s AND role<>'user' ORDER BY id DESC LIMIT 1",sid(who)) or {}
            picked=l.db.execute("select content from sessions where session_id=%s and id=any(%s::bigint[])",(sid(who),evidence.get("source_ids",[]))).fetchall()
            picked+=l.db.execute("select content from memories where scope=%s and id=any(%s::bigint[])",("conversation:feishu:"+str(sid(who)),evidence.get("memory_ids",[]))).fetchall()
            need=c.get("accept",[])
            def includes(text):return all(v in text for v in need) if need else None
            record=dict(id=c["id"],type=c["type"],preparation=prep[who],retrieved=picked,receipt=evidence,
                expected_retrieved=includes(str(picked)),expected_injected=includes(inj),expected_context=includes(context),
                expected_answer=includes(final),excluded_from_context=not any(x in context for x in c.get("forbid",[])),
                excluded_from_answer=not any(x in final for x in c.get("forbid",[])),answer=final,
                raw_model_text=(result['calls'][-1].get("reply",{}).get("content") if result["calls"] else None),
                guard=evidence.get("guard"),needs_manual_semantics=True,turn=result)
            rows.append(record)
            save(dst,data)
            print(c["id"],record["expected_retrieved"],record["expected_injected"],record["expected_answer"],record["excluded_from_context"],final[:170],flush=True)
if __name__=="__main__":run(*sys.argv[1:])
