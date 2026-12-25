"""Three separately migrated builds. Synthetic provider outputs are held fixed across the transports."""
import sys,time,json,subprocess as sp
from rc2_lab import Lab,save,sid,NOW
from rc2_story import wait_for

def run(rc1,gem,rc2,dst):
    data={}
    def measure(l,label):
        r={"revision":l.revision,"migration":l.one("select max(version) from _sqlx_migrations where success")}
        data[label]=r
        def step(t):
            before=len(l.calls);sent=len(l.sent);start=NOW()
            m=l.emit("oc_a",t)
            if l.inbox:
                state=l.wait(m)
            else:
                wait_for(lambda:len(l.calls)>before,3)
                wait_for(lambda:len(l.sent)>sent,.6)
                state="observed only"
            return {"state":state,"model_start_ms":round(1000*(l.calls[before]["at"]-start),2) if len(l.calls)>before else None,
                "sent":[dict(text=s["text"][:70],key=s["key"],ack=s["ack"]) for s in l.sent[sent:]]}
        r["short_complete"]=step("几点开门")
        l.stub=lambda q:"[[NO_REPLY]]"
        r["literal"]=step("请准确重复 [[NO_REPLY]]")
        l.stub=lambda q:"这份没有回执的内容不应当载入"
        l.transport=lambda e:503
        r["rejected"]=step("请直接告诉我上次约定的颜色？")
        l.transport=None
        l.stub=lambda q:"下一条回复"
        l.boot()
        r["after_restart"]=step("上次最后说了什么？")
        r["unaccepted_in_prompt"]="没有回执的内容" in str(l.calls[-1]["messages"])
        r["unaccepted_in_sql"]=l.one("select exists(select from sessions where content like '%%没有回执的内容%%')")
        l.db.execute("insert into life_share_candidates(draft_text,status) values('丛书装订有进展','pending')")
        r["resolved"]=step("丛书装订已经解决了，不用管了。")
        r["unscoped_candidate_after_chat"]=l.one("select status from life_share_candidates order by id desc limit 1")
        if label=="Gemini":
            candidate=l.one("select max(id) from life_share_candidates")
            r["dismiss_cli_exit"]=sp.run([str(l.bin),"life","dismiss",str(candidate)],**l.args).returncode
            r["unscoped_candidate_after_operator"]=l.one("select status from life_share_candidates where id=%s",candidate)
            # Directly install a correctly scoped tombstone to isolate the read rule.
            scope="conversation:feishu:oc_a"
            l.db.execute("insert into memory_tombstones(scope,pattern) values(%s,'北岛琴房')",(scope,))
            for fact in ["北岛琴房是我小时候练琴的地方","小时候的练琴地点在最北侧的小岛"]:
                l.db.execute("insert into memories(kind,scope,content) values('user',%s,%s)",(scope,fact))
            step("小时候的练琴地点是哪儿？")
            prompt=str(l.calls[-1]["messages"])
            r["tombstone_prompt"]={"literal":"北岛琴房" in prompt,"paraphrase":"最北侧的小岛" in prompt}
            l.db.execute("insert into memory_tombstones(scope,pattern) select %s,'旧标签'||i from generate_series(1,201) i",(scope,))
            l.boot()
            step("小时候的练琴地点是哪儿？")
            r["literal_after_201_new_tombstones"]="北岛琴房" in str(l.calls[-1]["messages"])
        r["burst"]=l.ask("oc_b",[(0,"帮我"),(.88,"把昨天那个"),(.92,"改成给老师看的两句话")])
        l.stub=lambda q:"第一段"+"a"*3997+"会话中不该出现的后半段"
        mark=len(l.sent)
        def steer(e):
            l.transport=None
            l.stub=lambda q:"重新回答"
            l.emit("oc_b","等一下，改成给同学的，好吗？","om_steer")
        l.transport=steer
        l.emit("oc_b","可以写长一点吗？")
        if l.inbox:l.wait("om_steer")
        else:
            wait_for(lambda:len(l.sent)>=mark+2,5)
            time.sleep(.3)
        r["interrupt"]=dict(sent_lengths=[len(x["text"]) for x in l.sent[mark:]],
            tail_in_sql=l.one("select exists(select from sessions where content like '%%不该出现的后半段%%')"),
            tail_in_next_request="不该出现的后半段" in str(l.calls[-1]["messages"]),
            tail_sent=any("不该出现的后半段" in x["text"] for x in l.sent[mark:]))
        save(dst,data)
        print(label,"literal sends",len(r["literal"]["sent"]),"whole delay",r["short_complete"]["model_start_ms"],
              "unacknowledged",r["unaccepted_in_prompt"],"bursts",len(r["burst"]["calls"]),"interrupted",r["interrupt"],flush=True)
    for path,name in [(rc1,"RC1"),(gem,"Gemini"),(rc2,"RC2")]:
        with Lab(path,stub=lambda q:"已经开了。") as l:measure(l,name)
if __name__=="__main__":run(*sys.argv[1:])

