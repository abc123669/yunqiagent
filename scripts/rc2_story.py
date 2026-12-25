"""Exercise the contact loop with real CLI commands, private webhook and local model.
Run during local 07:00–22:00. Only synthetic readings are injected, never a real recipient.
"""
import sys
import time
import subprocess as sp
from pathlib import Path
from rc2_lab import Lab, NOW, save, sid

def operator(l,*args):
    p=sp.run([str(l.bin),"state",*args],**l.args)
    if p.returncode:
        raise RuntimeError("operator step failed "+args[0])

def observe(l,prev,value,origin="bench-A",kind="observed"):
    operator(l,"observe","gallery","preview_p95","--source",origin,"--value",str(value),"--evidence",kind,"--expected-revision",str(prev))

def wait_for(cond,timeout=5):
    end=NOW()+timeout
    while NOW()<end:
        if cond():return True
        time.sleep(.05)
    return False

def status(l):
    return l.db.execute("select baseline,ready,status from companion_threads order by opened").fetchall()
def configure(l):
    operator(l,"watch-metric","oc_a","gallery","preview_p95","--topic","预览耗时","--unit","ms","--min-change","40")
def story(binary,out):
    data=dict(test="controlled local observations, replay dates, fake Feishu, actual Ollama",
              client_visible=None,turns=[],contacts=[],checks={})
    def checkpoint():
        save(out,data)
    def check(key,result):
        data["checks"][key]=bool(result)
        checkpoint()
        print(key,result,flush=True)
    with Lab(binary,life=True) as lab:
        data["revision"]=lab.revision
        def ask(t):
            r=lab.ask("oc_a",t,True)
            data["turns"].append(r)
            print(r["state"],t,[x["text"][:140] for x in r["sent"]],flush=True)
            checkpoint()
            return r
        lab.seed("oc_a",[(4,"user","有两件事没弄好：相机总是断连，图库的预览打开也慢。"),
                         (1,"user","相机线打算下周换。今晚只给图库试了缩小缩略图。")])
        ask("昨天那个办法还是没用")
        ask("先吃饭去了，回来聊")
        ack=ask("行")
        check("silence",not ack["sent"] and ack["state"] in ["closed","model_silence"])
        ask("/主动 开")
        observe(lab,0,490)
        configure(lab)
        ask("图库预览耗时还是有点长，哪天得想想办法。")
        check("consented_open",status(lab)==[(1,None,"open")])
        observe(lab,1,475)
        check("small_change_ignored",status(lab)==[(1,None,"open")])
        observe(lab,2,130,kind="inferred")
        check("inferred_ignored",status(lab)==[(1,None,"open")])
        observe(lab,3,220,origin="other")
        check("other_source_ignored",status(lab)==[(1,None,"open")])
        observe(lab,4,252)
        check("ready_before_restart",status(lab)==[(1,5,"ready")])
        mark=len(lab.sent)
        lab.boot()
        arrived=wait_for(lambda: lab.one("select count(*) from companion_contacts where outcome='accepted'")==1)
        data["contacts"]=lab.sent[mark:]
        check("delivered_to_a",arrived and len(data["contacts"])==1 and data["contacts"][0]["chat"]=="oc_a")
        lab.boot()
        proof=ask("你怎么知道的？")
        check("provenance",any("bench-A" in x["text"] and "490" in x["text"] and "252" in x["text"] for x in proof["sent"]))
        follow=ask("那现在就能认定是缩略图的功劳吗？")
        check("continuation",bool(follow["calls"]) and "252" in str(follow["calls"][0]["messages"]))
        check("no_duplicate",len(lab.sent)==mark+3)
        data["thread"]=status(lab)
        data["saved"]=lab.db.execute("select role,content,tool_calls from sessions where session_id=%s order by id",(sid("oc_a"),)).fetchall()
        checkpoint()
    # Each ending uses its own new cluster database with no daily fence from the positive path.
    for label,ending in [("resolved","已经解决了"),("off","/主动 关"),("busy","我正在开会，先别打扰"),("cancel","/主动 撤销"),
        ("withdraw","remove"),("quiet","dnd"),("invalid_dnd","invalid"),("silent_resolution","已经解决了，不用回了"),("informed","duplicate"),("replaced","replace"),("identity","identity")]:
        with Lab(binary,life=True,stub=lambda q:"收到。") as l:
            l.ask("oc_a","/主动 开")
            observe(l,0,480)
            configure(l)
            l.ask("oc_a","最近预览耗时太长了，回头再研究")
            observe(l,1,246)
            before=status(l)
            if ending=="remove":operator(l,"unwatch-metric","oc_a","gallery","preview_p95")
            elif ending=="replace":observe(l,2,242,kind="uncertain")
            elif ending=="invalid":
                with l.config.open("a",encoding="utf8") as f:f.write('[life.quiet_hours]\nstart=bad\n')
            elif ending=="dnd":
                with l.config.open("a",encoding="utf8") as f:f.write('[life.quiet_hours]\nstart="00:00"\nend="23:59"\n')
            elif ending=="duplicate":
                l.stub=lambda q:"预览耗时的新读数是 246 ms。"
                l.ask("oc_a","现在呢？")
            elif ending=="identity":l.allowed=["oc_b"]
            else:l.ask("oc_a",ending)
            count=len(l.sent)
            l.boot()
            time.sleep(.65)
            if ending=="dnd":
                l.config.write_text(l.config.read_text(encoding="utf8").split("[life.quiet_hours]")[0],encoding="utf8")
                l.boot()
                time.sleep(.55)
            check(label,before==[(1,2,"ready")] and len(l.sent)==count and not l.one("select exists(select 1 from companion_contacts where outcome='accepted')"))
            data.setdefault("endings",{})[label]=dict(before=before,after=status(l),sends=len(l.sent)-count)
            checkpoint()
    if not all(data["checks"].values()):raise SystemExit("incomplete story: inspect checks")
if __name__=="__main__":
    story(*sys.argv[1:])

