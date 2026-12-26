"""Replay developer-authored RC3a rolling drafts under the updated Rust compactor.
Question scoring is the same simple string rubric as rc3a_summary.py.
The new final answers use fresh local inference, not a recorded completion.
"""
import subprocess,json,sys
from rc2_lab import OPTIONS,MODEL,save,infer

def run(binary,prior,out):
    old=json.load(open(prior,encoding="utf8"))
    assert old["model"]==MODEL
    OPTIONS.update(old["options"])
    result=dict(model=MODEL,settings=OPTIONS,rows=[],old_hits=0,new_hits=0)
    for item in old["sets"]:
        prev=None
        checked=[]
        for n,t in enumerate(item["turns"],1):
            q=dict(epoch=n,previous=prev,lines=t["input"],summary=t["model"]["text"])
            r=json.loads(subprocess.check_output([binary],input=(json.dumps(q)+"\n").encode()))
            checked.append({k:v for k,v in r.items() if k not in ("system","user")})
            prev=r["applied"]
        oldrow=next(a for a in item["answers"] if a["mode"]=="guarded")
        tests=oldrow["tests"]
        msg,metrics=infer(dict(messages=[dict(role="system",content="只根据提供资料回答，分清改变前后、例外和计划。每个问题单独一行，按顺序给三个简短答案，不编号，不需要解释。"),dict(role="user",content=prev+"\n问题：\n"+"\n".join(t[0] for t in tests))]),MODEL)
        answer=msg.get("content","")
        lines=[s.strip() for s in answer.splitlines() if s.strip()]
        flags=[]
        for i,(_,need,ban) in enumerate(tests):
            line=lines[i] if i<len(lines) else ""
            flags.append(any(k in line for k in ([need] if isinstance(need,str) else need)) and ban not in line)
        result["rows"].append(dict(tests=tests,epochs=checked,prior=oldrow["observed"]["text"],new=answer,checks=flags,metrics=metrics))
        result["old_hits"]+=sum(oldrow["checks"])
        result["new_hits"]+=sum(flags)
        save(out,result)
        print(n,answer,flags,flush=True)
if __name__=="__main__":run(*sys.argv[1:])
