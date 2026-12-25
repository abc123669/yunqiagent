"""Two healthy private targets, one daily cap and a deliberately unlinked paraphrase."""
from rc2_lab import Lab,save,sid,NOW
from rc2_story import operator,wait_for
import time,sys

def run(exe,dst):
    report=dict(model="scripted, real SQL and loopback callbacks",client_visible=None,checks={})
    def check(name,ok):
        report["checks"][name]=bool(ok)
        save(dst,report)
        print(name,ok,flush=True)
    a,b="oc_a","oc_b"
    with Lab(exe,life=True,stub=lambda q:"收到。") as l:
        report["revision"]=l.revision
        for chat in (a,b):l.ask(chat,"/主动 开")
        for key,who,topic,base in [("print",a,"印刷耗时",250),("photo",b,"晒图耗时",370)]:
            operator(l,"observe",key,"round","--value",str(base),"--source","synthetic-meter","--evidence","observed")
            operator(l,"watch-metric",who,key,"round","--topic",topic,"--unit","ms","--min-change","38")
            l.ask(who,topic+"也太长了，哪天得想想办法。")
        for key,now in [("print",161),("photo",218)]:
            operator(l,"observe",key,"round","--value",str(now),"--expected-revision","1","--source","synthetic-meter","--evidence","observed")
        check("two_eligible_sessions",l.one("SELECT count(*) FROM companion_threads WHERE status='ready'")==2)
        mark=len(l.sent);l.boot()
        arrived=wait_for(lambda:l.one("SELECT count(*) FROM companion_contacts WHERE outcome='accepted'")==1,6)
        l.boot()
        time.sleep(1)
        attempts=l.sent[mark:]
        report["proactive"]=attempts
        check("one_shared_daily_attempt_across_restart",arrived and len(attempts)==1 and l.one("SELECT count(*) FROM companion_contacts")==1)
        check("right_metric_to_right_peer",bool(attempts) and all(
            ("印刷耗时" in x["text"] and x["chat"]==a and "晒图" not in x["text"]) or
            ("晒图耗时" in x["text"] and x["chat"]==b and "印刷" not in x["text"]) for x in attempts))
        for who in (a,b):l.ask(who,"/主动 关")
        mark=len(l.sent)
        when=NOW()+1
        for who,what in [(a,"甲的样片"),(b,"乙的海报")]:
            l.db.execute("INSERT INTO life_reminders(channel,session_key,content,due_at) VALUES('qq',%s,%s,now()+interval '1 second')",("feishu:"+who,what))
        received=wait_for(lambda:l.one("select count(*) from life_reminders where status='delivered'")==2,93)
        confirmed=[dict(**x,after_due_seconds=round(x["at"]-when,3)) for x in l.sent[mark:]]
        report["reminders"]=confirmed
        check("both_visible_at_mock_within_90",received and len(confirmed)==2 and all(0<=r["after_due_seconds"]<=90 and r["ack"] for r in confirmed))
        check("neither_target_crossed",len(confirmed)==2 and {(r["chat"],"甲的样片" in r["text"],"乙的海报" in r["text"]) for r in confirmed}=={(a,True,False),(b,False,True)})
    with Lab(exe,life=False,stub=lambda q:"不确定。") as l:
        l.ask(a,"/记住 自行车放在蓝色院门后。")
        l.ask(a,"/记住 单车停在天青色入口的背面。")
        l.ask(a,"/记住 书画周四装裱。")
        l.ask(a,"/忘记 蓝色院门")
        l.boot()
        probe=l.ask(a,"单车放在什么地方？",True)
        still_visible="天青色入口" in str(probe["calls"])
        report["known_residual"]=dict(unlinked_restatement_reached_model=still_visible,request=probe,assessment="not covered automatically; no literal alias or source edge")
        check("literal_removed","蓝色院门" not in str(probe["calls"]))
        print("unlinked_restatement_reached_model",still_visible,flush=True)
        l.ask(a,"/忘记 蓝色院门 || 天青色入口")
        l.boot()
        second=l.ask(a,"单车放在什么地方？",True)
        check("manual_alias_removed_both",all(s not in str(second["calls"]) for s in ["蓝色院门","天青色入口"]))
        check("unrelated_record_untouched",l.one("select count(*) from memories where scope=%s and content like '%%装裱%%'","conversation:feishu:"+str(sid(a)))==1)
    if not all(report["checks"].values()):raise SystemExit(1)
if __name__=="__main__":run(*sys.argv[1:])
