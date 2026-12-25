"""Synthetic scoped erase, paraphrase, partial retention, late worker, re-teach and correction probes."""
import json, sys
import psycopg
from rc2_lab import Lab,sid,save
from rc2_story import observe,operator
def run(binary,out):
    data={"client_visible":None,"model":"scripted","checks":{}}
    def verify(name,ok):
        data["checks"][name]=bool(ok)
        print(name,bool(ok),flush=True)
        save(out,data)
    a,b="oc_a","oc_b"
    scope="conversation:feishu:"+str(sid(a))
    other="conversation:feishu:"+str(sid(b))
    with Lab(binary,life=True,stub=lambda q:"记下了你的两件事。") as l:
        data["revision"]=l.revision
        l.ask(a,"/主动 开")
        observe(l,0,480)
        operator(l,"watch-metric",a,"gallery","preview_p95","--topic","旧书亭","--unit","ms","--min-change","40")
        operator(l,"observe","lecture","noise","--source","meter-B","--value","35","--evidence","observed","--expected-revision","0")
        operator(l,"watch-metric",a,"lecture","noise","--topic","讲座","--unit","dB","--min-change","4")
        text="旧书亭的代号是空篓，也叫叉尾燕。周四的讲座在石塔厅。"
        for c in [a,b]:
            r=l.ask(c,"/记住 "+text)
            verify("command_"+c,r["state"]=="accepted" and "已在当前会话" in str(r["sent"]))
        l.ask(a,"旧书亭的代号是空篓，也叫叉尾燕，哪天再看看。周四的讲座在石塔厅。")
        old=l.one("select id from sessions where session_id=%s and role='user' order by id desc limit 1",sid(a))
        observe(l,1,246)
        verify("active_candidate",l.one("select count(*) from companion_threads where status='ready'")==1)
        l.stub=lambda q:"小摊在冬季曾有个柳编器物的称呼"
        # This response contains none of the literal names. Its actual retrieval must carry source IDs.
        l.ask(a,"上次给那个亭子取的代号是什么？")
        verify("trace",l.one("select tool_calls from sessions where session_id=%s and role='assistant' order by id desc limit 1",sid(a)).get("memory_ids"))
        mid=l.one("select id from memories where scope=%s and kind='user' limit 1",scope)
        for kind,body,meta in [
            ("session_summary","鸟类绰号的地方，冬季运营",{"source":"archive","verification":"unverified"}),
            ("env","木编容器的代称",{"source_ids":[old],"verification":"unverified"}),
            ("skill","冬季使用的另一个比喻",{"memory_ids":[mid],"verification":"unverified"}),
            ("user","多带一套笔芯",{"source":"user","verification":"confirmed"})]:
            l.db.execute("insert into memories(kind,scope,content,meta) values(%s,%s,%s,%s::jsonb)",(kind,scope,body,json.dumps(meta)))
        l.db.execute("INSERT INTO memory_change_proposals(memory_id,memory_created_at,base_updated_at,proposed_content,content_digest) SELECT id,created_at,updated_at,'提案里的柳条',decode('cc','hex') FROM memories WHERE id=%s",(mid,))
        l.db.execute("UPDATE conversation_state SET todos=%s::jsonb,revision=revision+1 where session_id=%s",
                     (json.dumps([{"text":"帮叉尾燕找张字帖","status":"pending"},{"text":"给讲座录音","status":"pending"}]),sid(a)))
        for who in [a,b]:
            l.db.execute("INSERT INTO life_reminders(session_key,channel,content,due_at) VALUES(%s,'qq','去叉尾燕那里',now()+interval '5 days')",("feishu:"+who,))
        old_epoch=l.one("select epoch from conversation_epochs where scope=%s",scope)
        old_summary=l.one("select content from memories where scope=%s and kind='session_summary'",scope)
        assert old_summary
        l.ask(a,"请忘记空篓")
        after=l.one("select epoch from conversation_epochs where scope=%s",scope)
        verify("epoch",after==old_epoch+1)
        check=l.db.execute("select m.subject,t.status from companion_threads t join companion_watches m on m.id=t.watch_id join companion_consent p on p.session_id=m.session_id and p.enabled and p.since<=t.opened order by m.subject").fetchall()
        verify("unrelated_same_turn_interest",check==[("lecture","open")])
        for name,stamp in [("unfenced",None),("stale",old_epoch)]:
            try:
                with l.db.transaction():
                    if stamp is not None:
                        l.db.execute("select set_config('yunqi.source_scope',%s,true),set_config('yunqi.source_epoch',%s,true)",(scope,str(stamp)))
                    l.db.execute("insert into memories(kind,scope,content) values('session_summary',%s,%s)",(scope,"旧摊子是用树枝做的器皿"))
            except psycopg.Error as err:
                verify(name+"_paraphrase_rejected",err.sqlstate=="40001")
            else:verify(name+"_paraphrase_rejected",False)
        l.boot()
        l.stub=lambda q:"这里没有这个名字的可用记录。"
        check=l.ask(a,"你还记得以前那个地方的名字吗？",True)
        raw={"memories":l.db.execute("select kind,content,meta from memories where scope=%s",(scope,)).fetchall(),
             "lines":l.db.execute("select role,content,tool_calls from sessions where session_id=%s",(sid(a),)).fetchall(),
             "tasks":l.one("select todos from conversation_state where session_id=%s",sid(a)),
             "revisions":l.db.execute("select r.content from memory_revisions r join memories m on m.id=r.memory_id where m.scope=%s",(scope,)).fetchall(),
             "proposals":l.db.execute("select proposed_content from memory_change_proposals where memory_id=%s",(mid,)).fetchall(),
             "reminder":l.db.execute("select status,content from life_reminders where session_key='feishu:oc_a'").fetchall(),
             "source":check["calls"]}
        data["after_delete"]=raw
        block=str(raw)
        for k in ["空篓","叉尾燕","鸟类绰号","柳编器物","柳条","木编容器","另一个比喻","树枝做的器皿"]:
            verify("absent_"+k,k not in block)
        verify("no_contact",not l.one("select exists(select from companion_threads where status='ready')") and not l.one("select exists(select from companion_contacts)"))
        verify("same_message","石塔厅" in str(raw["lines"]) and "石塔厅" in str(raw["memories"]))
        verify("other_items","给讲座录音" in str(raw["tasks"]) and "多带一套笔芯" in str(raw["memories"]))
        verify("neighbour","空篓" in l.one("select content from memories where scope=%s",other) and l.one("select status from life_reminders where session_key='feishu:oc_b'")=="pending")
        verify("cancelled",raw["reminder"][0][0]=="cancelled")
        r=l.ask(a,"/记住 我现在用空篓指新的背包。")
        verify("retaught","已在当前会话" in str(r["sent"]) and "新的背包" in str(l.ask(a,"/记忆 空篓")["sent"]))
        r=l.ask(a,"/更正 新的背包 => 现在空篓是帐篷的名称")
        verify("correction",r["state"]=="accepted" and "帐篷" in str(l.ask(a,"/记忆 空篓")["sent"]) and l.one("select exists(select from memory_revisions where content like '%%新的背包%%')"))
        l.ask(a,"/忘记 新的背包")
        verify("old_revision_only",not l.one("select exists(select from memory_revisions where content like '%%新的背包%%')") and "帐篷" in str(l.ask(a,"/记忆 空篓")["sent"]))
    if not all(data["checks"].values()):raise SystemExit("see failed checks")
if __name__=="__main__":run(*sys.argv[1:])
