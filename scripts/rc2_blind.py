"""Build an offline, left/right-randomized trial. No scoring is performed here."""
import json,sys,time,secrets,hashlib
from pathlib import Path
from rc2_lab import Lab,PairedInputs,save,NOW,OPTIONS,MODEL
def render(folder,raw):
    paths=Path(folder)
    blind=paths/"blind";blind.mkdir(exist_ok=True)
    mapping=paths/"answer-key";mapping.mkdir(exist_ok=True)
    groups=[]
    key={}
    for i,(case,sides) in enumerate(zip(raw["cases"],raw["rows"]),1):
        rc2side=secrets.choice(["left","right"])
        key[str(i)]=rc2side
        group=dict(title=case["title"],history=case["history"])
        for col in ["left","right"]:
            entries=[]
            for row in sides["RC2" if col==rc2side else "RC1"]:
                stream=[dict(ms=x["ms"],speaker="我",text=x["text"]) for x in row["inputs"]]
                stream.extend(dict(ms=x["ms"],speaker="小云",text=x["text"]) for x in row["sent"] if x["ack"])
                if not any(x["ack"] for x in row["sent"]):
                    stream.append(dict(ms=row["elapsed_ms"],speaker="记录",text="本轮没有发出气泡"))
                entries.append(dict(offset_ms=row["offset_ms"],events=sorted(stream,key=lambda e:e["ms"])))
            group[col]=entries
        groups.append(group)
    nonce=secrets.token_hex(8)
    save(mapping/"map.json",dict(book=nonce,RC2=key,revisions=raw["revisions"]))
    book=dict(book=nonce,groups=groups)
    save(blind/"anonymous.json",book)
    template=Path(__file__).with_name("rc2_judge.html").read_text(encoding="utf8")
    payload=json.dumps(book,ensure_ascii=False).replace("<",r"\u003c")
    (blind/"打开盲评.html").write_text(template.replace("__ANONYMOUS_BOOK__",payload),encoding="utf8")

def run(old,new,out,corpus="rc2_trial_cases.json"):
    path=Path(out);path.mkdir(parents=True,exist_ok=False)
    cases_path=Path(__file__).with_name(corpus)
    cases=json.loads(cases_path.read_text(encoding="utf8"))
    assert len(cases)==20
    channels=["oc_book"+str(i) for i in range(20)]
    rows=[]
    with Lab(old,allow=channels) as a, Lab(new,allow=channels) as b:
        a.paired=b.paired=PairedInputs()
        raw=dict(cases=cases,rows=rows,model=MODEL,options=OPTIONS,revisions={"RC1":a.revision,"RC2":b.revision},
                 case_sha256=hashlib.sha256(cases_path.read_bytes()).hexdigest(),condition="synthetic histories, live local chat model, 422 on one explicitly marked turn, loopback Feishu")
        for i,case in enumerate(cases):
            who=channels[i]
            sample={"RC1":[],"RC2":[]}
            for name,l in ([("RC1",a),("RC2",b)] if i%2==0 else [("RC2",b),("RC1",a)]):
                l.seed(who,case["history"])
                t0=NOW()
                for k,utterance in enumerate(case["turns"]):
                    if k:time.sleep(.72)
                    l.stub=(lambda q:422) if k==case.get("fault") else None
                    l.case_key=(i,k)
                    offset=round(1000*(NOW()-t0),1)
                    item=l.ask(who,utterance,True)
                    item["offset_ms"]=offset
                    sample[name].append(item)
            rows.append(sample)
            raw["controls"]=a.paired.stats()
            save(path/"raw.json",raw)
            print(i+1,case["title"],[len(s) for s in sample.values()],flush=True)
    render(path,raw)
if __name__=="__main__":run(*sys.argv[1:])
