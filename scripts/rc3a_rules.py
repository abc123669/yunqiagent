"""Synthetic response-preservation probes; use the isolated loopback build only."""
from rc2_lab import Lab,save,sid
from rc2_edges import tool
import sys
def run(binary,out):
    rows=[]
    with Lab(binary,stub=lambda _:"") as lab:
        a="oc_a"
        cases=[
            ("你是不是会提醒我？","我不会提醒你的。"),
            ("看一下待办状态。","还没标记为已完成。"),
            ("帮我写一条提醒的反面例子，不实际设置。","我不会提醒你，也没有建立新的日程。"),
            ("前天说的那个人会游泳吗？","不知道他会不会游泳，但那份报名表还没填写。"),
            ("我昨天在开会。","辛苦了，会议还顺利吗？"),
            ("午饭搞定了。","吃的什么？")]
        lab.ask(a,"/主动 开")
        consent=lab.one("select since from companion_consent where session_id=%s",sid(a))
        for user,body in cases:
            lab.stub=lambda _,body=body:body
            result=lab.ask(a,user)
            rows.append(dict(input=user,model=body,sent=[m["text"] for m in result["sent"]],state=result["state"],
                match="".join(m["text"] for m in result["sent"])==body))
        same=lab.one("select since=%s and enabled and paused_until is null from companion_consent where session_id=%s",consent,sid(a))
        lab.stub=lambda q:"收到。" if q["messages"][-1]["role"]=="tool" else tool("remind",action="add",content="寄发票给林姐",when="+10m")
        r=lab.ask(a,"十分钟后提醒我给林姐寄发票。")
        n=lab.one("select count(*) from life_reminders where content='寄发票给林姐'")
        lab.stub=lambda q:tool("remind",action="add",content="寄发票给小胡",when="+10m")
        denied=lab.ask(a,"十分钟后提醒我给林姐寄发票。")
        unsafe=lab.one("select count(*) from life_reminders where content='寄发票给小胡'")
        checks=dict(ordinary_responses=all(r["match"] for r in rows),consent_unchanged=same,allowed=n==1,denied=unsafe==0)
        save(out,dict(revision=lab.revision,messages=rows,permitted=r,refused=denied,checks=checks))
        print(checks)
        assert all(checks.values())
if __name__=="__main__":run(*sys.argv[1:])
