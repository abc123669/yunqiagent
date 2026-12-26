"""Real Feishu loopback and PostgreSQL. First 32 tools and failure use a scripted
provider. Only the post-restart answer uses the local model. No external chat."""
import sys, json
from pathlib import Path
from rc2_lab import Lab, MODEL, save, sid
from rc2_edges import tool

def run(exe,output):
    case="oc_a"
    count=0
    checks={}
    data={"checks":checks,"model_after_restart":MODEL}
    def step(q):
        nonlocal count
        count+=1
        if count>32:return 422
        result=tool("time",action="add",time="2026-06-03 09:00",amount=count,unit="minutes",zone="UTC")
        result["tool_calls"][0]["id"]=f"clock_{count}"
        result["content"]="还在计算，先看看。"
        return result
    with Lab(exe,stub=step) as lab:
        data["revision"]=lab.revision
        first=lab.ask(case,"核对一组出发时间。从 2026-06-03 09:00 UTC 起依次加 1 到 32 分钟，各算一次。最后只需报告最后时间。")
        data["interrupted"]={k:v for k,v in first.items() if k!="calls"}
        receipts=lab.db.execute("select tool,state,evidence from action_receipts where session_id=%s order by id",(sid(case),)).fetchall()
        data["receipts"]=receipts
        checks["interruption"]=first["state"]=="error" and len(receipts)==32 and all(r[1]=="returned" for r in receipts)
        checks["no_preambles"]=all("还在计算" not in x["text"] and "[cid:" not in x["text"] for x in first["sent"])
        save(output,data)
        lab.close()
        lab.db.execute("insert into sessions(session_id,role,content) select %s, 'user', '与行程无关的花市笔记 '||i from generate_series(1,320)i",(sid(case),))
        lab.stub=None
        lab.boot()
        reply=lab.ask(case,"继续，直接报告上次计算的最后时间，不要重算。",True)
        data["resumption"]=reply
        checks["retrieved"]=bool(reply["calls"]) and "09:32" in str(reply["calls"][0]["messages"])
        checks["no_replay"]=lab.one("select count(*) from action_receipts where session_id=%s",sid(case))==32
        checks["time_in_answer"]="09:32" in str(reply["sent"]) or "9点32" in str(reply["sent"])
        save(output,data)
        print("resumption",reply["sent"],checks,flush=True)
        lab.stub=lambda q:"十二。"
        other="oc_b"
        items=[dict(text="寄画册",status="pending"),dict(text="取印章",status="pending")]
        lab.db.execute("insert into conversation_state(session_id,channel,todos) values(%s,'feishu',%s::jsonb)",(sid(other),json.dumps(items)))
        # Backdate on INSERT. An UPDATE of an existing user source is
        # deliberately interpreted as a revision and invalidates approval.
        lab.db.execute("alter table sessions alter column created_at set default now()-interval '9 minutes'")
        offer=lab.ask(other,"请把第二项标为完成，先问我确认")
        lab.db.execute("alter table sessions alter column created_at set default now()")
        aside=lab.ask(other,"顺便问一下，十加二是多少？")
        lab.boot()
        ack=lab.ask(other,"可以。")
        todos=lab.one("select todos from conversation_state where session_id=%s",sid(other))
        data["aside"]=[offer,aside,ack,todos]
        checks["ack_after_aside"]=todos[1]["status"]=="done" and todos[0]["status"]=="pending"
        lab.stub=lambda q:"甲\n乙\n丙\n丁"
        many=lab.ask(other,"分四条发")
        data["shards"]=many
        checks["four_acks"]=len(many["sent"])==4 and lab.one("select content from sessions where session_id=%s and role='assistant' order by id desc limit 1",sid(other))=="甲\n乙\n丙\n丁"
        save(output,data)
        print(checks,flush=True)
        assert all(checks.values())
if __name__=="__main__":run(*sys.argv[1:])
