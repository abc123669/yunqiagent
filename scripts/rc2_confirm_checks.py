"""Consent is tied to an actual delivery, not a conversational habit."""
import sys,json,time
from rc2_lab import Lab,save,sid
from rc2_edges import tool
from rc2_story import wait_for

def run(exe,path):
    result=dict(provider="scripted",transport="local",checks={},observed={})
    def check(tag,ok,data):
        result["checks"][tag]=bool(ok)
        result["observed"][tag]=data
        save(path,result)
        print(tag,bool(ok),flush=True)
    a,b="oc_a","oc_b"
    with Lab(exe,stub=lambda q:"我还没改清单。") as l:
        result["revision"]=l.revision
        def pending(who):
            return l.one("select todos from conversation_state where session_id=%s",sid(who))
        def seed(who):
            items=[dict(text="归还展架",status="pending"),dict(text="交收据",status="pending")]
            l.db.execute("insert into conversation_state(session_id,channel,todos) values(%s,'feishu',%s::jsonb) on conflict(session_id) do update set todos=excluded.todos,revision=conversation_state.revision+1",(sid(who),json.dumps(items)))
        seed(a);seed(b)
        proposal="请把第二项标为完成，先问我确认"
        first=l.ask(a,proposal)
        check("offer_before_action",not first["calls"] and pending(a)[1]["status"]=="pending",first)
        l.ask(b,"行")
        l.boot()
        ack=l.ask(a,"行")
        check("bound_confirmation_after_restart",not ack["calls"] and pending(a)[0]["status"]=="pending" and pending(a)[1]["status"]=="done" and pending(b)[1]["status"]=="pending",dict(ack=ack,a=pending(a),b=pending(b)))
        seed(a);l.ask(a,proposal);seed(a)
        invalid=l.ask(a,"行")
        check("revision_changed",pending(a)[1]["status"]=="pending",invalid)
        l.ask(a,proposal)
        l.ask(a,"/记忆")
        invalid=l.ask(a,"行")
        check("intervening_command",pending(a)[1]["status"]=="pending",invalid)
        l.transport=lambda e:"disconnect"
        lost=l.ask(a,proposal)
        l.transport=None
        l.boot()
        ack=l.ask(a,"行")
        check("unacknowledged_offer",pending(a)[1]["status"]=="pending" and lost["state"]=="unconfirmed",dict(lost=lost,reply=ack))
        l.ask(a,proposal)
        l.db.execute("update sessions set created_at=now()-interval '1 hour' where session_id=%s",(sid(a),))
        late=l.ask(a,"行")
        check("expired_offer",pending(a)[1]["status"]=="pending",late)
        l.stub=lambda q:"第一声\n第二声"
        r=l.ask(a,"分两条发")
        check("natural_shards",len(r["sent"])==2 and r["sent"][0]["key"]!=r["sent"][1]["key"] and
              l.one("select content from sessions where session_id=%s and role='assistant' order by id desc limit 1",sid(a))=="第一声\n第二声",r)
        l.stub=lambda q:422 if q["messages"][-1]["role"]=="tool" else tool("remind",action="add",content="带纸",when="+10m")
        r=l.ask(a,"十分钟后提醒我带纸")
        check("failure_after_success",l.one("select count(*) from life_reminders where content='带纸'")==1 and r["state"]=="error" and "提醒已经更新" in str(r["sent"]),r)
        l.stub=lambda q:"好"
        r=l.ask(a,"保管箱登记在陆黎名下，不用回复")
        l.boot()
        qa=l.ask(a,"保管箱登记给谁了？",True)
        check("quiet_keeps_statement",not r["calls"] and not r["sent"] and "陆黎" in str(qa["calls"]),dict(quiet=r,read=qa))
        # Emulate an authorized but unclaimed v34 callback and one whose sender does not match.
        l.close()
        for key,sender in [("old_good","ou_a"),("old_wrong","ou_alien")]:
            event=dict(chat_id=a,chat_type="p2p",sender_open_id=sender,message_id=key,kind="text",text="老队列里的问题？",
                       image=None,audio=None,unsupported=None)
            l.db.execute("insert into feishu_inbox(app_id,message_id,payload) values('cli_fixture',%s,%s::jsonb)",(key,json.dumps(event)))
        mark=len(l.sent)
        l.boot()
        assert wait_for(lambda:l.one("select outcome from feishu_inbox where message_id='old_good'")=="accepted")
        states=l.db.execute("select message_id,outcome,session_id is not null from feishu_inbox where message_id like 'old_%' order by message_id").fetchall()
        check("recover_known_peer_only",states==[("old_good","accepted",True),("old_wrong","revoked",False)] and len(l.sent)-mark==1,states)
    if not all(result["checks"].values()):raise SystemExit("review failed checks")
if __name__=="__main__":run(*sys.argv[1:])
