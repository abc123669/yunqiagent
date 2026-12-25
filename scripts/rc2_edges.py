"""Adversarial timing, real SQL/tool execution and HTTP with a scripted provider.
Every run creates disposable databases. No external network access.
"""
import sys, time, json, threading, contextlib
from rc2_lab import Lab, NOW, sid, save
from rc2_story import wait_for
def tool(name,**args):
    return dict(role="assistant",content="",tool_calls=[dict(id="native",type="function",
        function=dict(name=name,arguments=json.dumps(args,ensure_ascii=False)))])
def run(binary,out):
    result=dict(provider="scripted",transport="loopback",client_visible=None,checks={},details={})
    def verify(key,cond,detail=None):
        result["checks"][key]=bool(cond)
        if detail is not None:result["details"][key]=detail
        save(out,result)
        print(key,bool(cond),flush=True)
    a,b="oc_a","oc_b"
    with Lab(binary,stub=lambda q:"先歇会，晚安。") as l:
        result["revision"]=l.revision
        l.ask(a,"明早再说吧")
        shut=l.ask(a,"行")
        verify("ack_close",not shut["sent"] and not shut["calls"] and shut["state"]=="closed",shut)
        l.stub=lambda q:"要把第二项改成已完成吗？"
        l.ask(a,"我还有一条清单没处理")
        l.stub=lambda q:tool("todo",action="write",items=[dict(text="未经授权")])
        ack=l.ask(a,"行")
        verify("ack_no_new_authority",ack["sent"] and not l.one("select todos from conversation_state where session_id=%s",sid(a)),ack)
        l.stub=lambda q:"这纸箱看起来比猫还大。"
        l.ask(a,"你看这只猫")
        l.stub=lambda q:tool("leave_space")
        quiet=l.ask(a,"哈哈哈哈")
        verify("native_silence",quiet["state"]=="model_silence" and not quiet["sent"],quiet)
        illegal=l.ask(a,"明天怎么走？")
        verify("question_rejects_silence",illegal["sent"] and illegal["state"]!="model_silence",illegal)
        l.stub=lambda q:"[[NO_REPLY]]"
        quote=l.ask(a,"重复这段 [[NO_REPLY]]")
        verify("literal",quote["sent"][0]["text"]=="[[NO_REPLY]]",quote)
        l.stub=lambda q:dict(role="assistant",content="",reasoning_content="private-placeholder")
        blank=l.ask(a,"帮我找找以前说的地址")
        verify("empty_error",bool(blank["sent"]) and blank["state"] in ("empty","error") and "private-placeholder" not in str(blank["sent"]),blank)
        l.stub=lambda q:422
        err=l.ask(a,"换条线路好吗")
        verify("provider_error",err["state"]=="error" and bool(err["sent"]),err)
        l.stub=lambda q:"还想补充什么？"
        wait=l.ask(a,"帮我")
        verify("bounded_wait",wait["sent"] and 1800<wait["elapsed_ms"]<5600,wait)
        l.stub=lambda q:"计数"
        burst=l.ask(a,[(0,"麻烦你"),(.91,"把前天那个"),(1.17,"压到一句给编辑看的说明")],True)
        verify("burst",len(burst["sent"])==1 and "麻烦你\n把前天那个\n压到一句给编辑看的说明" in burst["calls"][0]["messages"][-1]["content"],burst)
        fast=l.ask(a,"最晚几点？")
        verify("direct",fast["calls"][0]["start_ms"]<500,fast)
        start=len(l.sent)
        l.emit(a,"跨身份假消息",sender="ou_other")
        l.emit("oc_not_allowed","不应收到")
        time.sleep(.2)
        verify("other_identity_rejected",len(l.sent)==start)
        def snapshot():
            return l.db.execute("select role,left(content,80),tool_calls from sessions where session_id=%s order by id desc limit 4",(sid(a),)).fetchall()
        def inject_during_model(q):
            l.stub=lambda q:"改口后的新答复"
            l.emit(a,"等一下，改成短的","om_correct")
            return "作废的长稿"
        l.stub=inject_during_model
        first=l.emit(a,"拟一份邀请函")
        state=l.wait(first)
        l.wait("om_correct")
        verify("new_during_generation",state=="superseded" and "作废的长稿" not in str(l.sent[start:])+str(snapshot()) and len(l.sent)==start+1,snapshot())
        def schedule(q):
            l.stub=lambda q:"只处理后一句"
            l.emit(a,"先别加，撤回","om_hold")
            return tool("remind",action="add",content="送伞",when="+30m")
        l.stub=schedule
        mid=l.emit(a,"30 分钟后提醒我送伞")
        l.wait(mid);l.wait("om_hold")
        verify("new_before_tool",l.one("select count(*) from life_reminders")==0,snapshot())
        # Hold the reminder insert on a table lock. A real callback arrives
        # while the tool is waiting inside PostgreSQL, after its durable intent.
        def execute(q):
            if q["messages"][-1]["role"]=="tool":return "不要让用户看到这一段旧稿"
            return tool("remind",action="add",content="收图纸",when="+20m")
        l.stub=execute
        mark=len(l.sent)
        l.db.execute("BEGIN")
        try:
            l.db.execute("LOCK TABLE life_reminders IN ACCESS EXCLUSIVE MODE")
            mid=l.emit(a,"20 分钟后提醒我收图纸","om_tool")
            locked=wait_for(lambda:l.one("select exists(select from pg_locks where relation='life_reminders'::regclass and locktype='relation' and mode='RowExclusiveLock' and not granted)"),6)
            l.emit(a,"等一下，刚才执行到哪了？","om_action")
        finally:l.db.execute("COMMIT")
        l.stub=lambda q:"刚才的操作请核对"
        superseded=l.wait(mid);l.wait("om_action")
        l.emit(a,"20 分钟后提醒我收图纸","om_tool")
        time.sleep(.16)
        verify("inflight_tool_receipt",locked and superseded=="superseded" and l.one("select count(*) from life_reminders")==1
            and len(l.sent)==mark+1 and (("已执行成功" in str(l.calls[-1]["messages"])) or ("提醒操作已经成功" in str(l.sent[mark:]) and snapshot()[0][2].get("guard")=="receipt")),
            dict(locked=locked,state=superseded,rows=snapshot(),sent=l.sent[mark:],context=l.calls[-1]["messages"][-3:]))
        def repeated(q):return tool("remind",action="add",content="浇花",when="+10m")
        l.stub=repeated
        duplicate=l.ask(a,"10 分钟后提醒我浇花")
        verify("no_repeat_tool",l.one("select count(*) from life_reminders where content='浇花'")==1,duplicate)
        l.stub=lambda q:"新稿已收到"
        def old_shards(q):
            l.stub=lambda q:"重新说完"
            return "前段"+"甲"*3998+"不应发到客户端的后半段"
        def steer(e):
            l.transport=None
            l.emit(a,"换成另一种语气","om_part")
        l.stub=old_shards
        l.transport=steer
        mark=len(l.sent)
        old=l.emit(a,"分段写一篇长文")
        partial=l.wait(old);l.wait("om_part")
        verify("partial",partial=="partial" and len(l.sent)==mark+2 and "前段" in str(l.calls[-1]["messages"])
            and "不应发到客户端" not in str(l.calls[-1]["messages"])+str(l.sent[mark:]),
            dict(state=partial,rows=snapshot()))
        l.stub=lambda q:"确认限流"
        def limit(e):
            l.transport=None
            return 429
        l.transport=limit
        backoff=l.ask(a,"重试一次")
        keys=[s["key"] for s in backoff["sent"]]
        verify("stable_reject_retry_key",len(keys)==2 and keys[0] and keys[0]==keys[1],keys)
        def steer_limit(e):
            l.transport=None
            l.emit(a,"取消上个说法","om_backoff")
            return 429
        mark=len(l.sent)
        l.transport=steer_limit
        old=l.emit(a,"旧说法")
        cancelled=l.wait(old);l.wait("om_backoff")
        verify("steer_in_429_backoff",cancelled=="superseded" and len(l.sent)==mark+2)
        l.transport=lambda e:"disconnect"
        mark=len(l.sent)
        l.stub=lambda q:"回执丢了的稿子"
        mid=l.emit(a,"投递测试")
        unknown=l.wait(mid)
        l.transport=None
        l.boot()
        l.emit(a,"重投",mid)
        l.stub=lambda q:"重新开始"
        l.ask(a,"刚才说到哪")
        verify("ack_loss_no_retry",unknown=="unconfirmed" and len(l.sent)==mark+2 and "回执丢了的稿子" not in str(l.calls[-1]["messages"]),snapshot())
        # Kill the worker after first receipt, holding the second HTTP request open.
        gate=threading.Event()
        def stall(e):
            if "未确认尾部" in e["text"]:
                gate.set()
                time.sleep(.85)
                return "disconnect"
        l.stub=lambda q:"已确认首部"+"乙"*3995+"未确认尾部"
        l.transport=stall
        old=l.emit(b,"长文重启测试")
        assert gate.wait(10)
        l.close()
        l.transport=None
        l.stub=lambda q:"看到了前半段"
        l.boot();l.emit(b,"长文重投",old)
        reply=l.ask(b,"刚才说到哪了？")
        prev=str(l.calls[-1]["messages"])
        verify("restart_after_first_shard","已确认首部" in prev and "未确认尾部" not in prev and "前半段" in prev and len(reply["sent"])==1,
               l.db.execute("select role,left(content,20),tool_calls from sessions where session_id=%s order by id",(sid(b),)).fetchall())
    # Real 60-second ticker, two targets, and a failed acknowledgment.
    with Lab(binary,stub=lambda q:"ok") as l:
        for who in [a,b]: l.ask(who,"建立绑定")
        l.sent.clear()
        due=NOW()+1
        for who,body in [(a,"拿样书"),(b,"领底片")]:
            l.db.execute("INSERT INTO life_reminders(session_key,channel,content,due_at) VALUES(%s,'qq',%s,now()+interval '1 second')",("feishu:"+who,body))
        l.transport=lambda e:"disconnect" if e["chat"]==b else None
        arrived=wait_for(lambda:len(l.sent)==2,92)
        time.sleep(.35)
        l.boot()
        time.sleep(.8)
        rows=l.db.execute("select session_key,status from life_reminders order by session_key").fetchall()
        emitted=[{**e,"at":round(e["at"]-due,3)} for e in l.sent]
        verify("reminder_90s_mock_receipt",arrived and rows==[("feishu:oc_a","delivered"),("feishu:oc_b","review")]
               and len(emitted)==2 and all(0<=e["at"]<=90 and ((e["chat"]==a and "拿样书" in e["text"]) or (e["chat"]==b and "领底片" in e["text"])) for e in emitted),
               dict(rows=rows,emitted=emitted))
    if not all(result["checks"].values()):raise SystemExit("see failed checks")
if __name__=="__main__":run(*sys.argv[1:])
