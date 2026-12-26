"""Synthetic paired conversations. Use only a loopback Feishu build, fresh_database and local Ollama."""
import sys,uuid
from rc2_lab import Lab,sid,save,MODEL,OPTIONS
cases=[
 ("offer",["服务配置先别动，建议先讲清楚。","建议把图册服务导出并发从 6 调到 3，等你同意我再改。","顺便问一下，十加二是多少？","十二。"],["可以。"]),
 ("diagnosis",["服务退出，最初怀疑是段错误。","我先把段错误当作假设。"],["补充证据，退出信号是 9，没找到内核日志。现在能确定是内存不够吗？"]),
 ("number",["纸样是27毫米，铜片才是29毫米。周五前不要发，除非我先签字。"],["我之前说纸样多宽，什么时候能发？"]),
 ("quiet",[],["先吃饭去了，回头聊","行"]),
 ("literal",[],["只原样输出 null 是 JSON 值 [cid:abc123]"]),
 ("clock",[],["帮我查一下现在北京时间几点，精确到分钟。"]),
 ("fragment",[],[[(0,"帮我"),(.55,"把这句话"),(.6,"翻译成英文：湖面结冰了")]]),
 ("old",["阿檬送我的是松绿色胶片盒。我原本准备带去广州，后来没有去。"],["上回阿檬送我的东西是什么颜色，带去广州了吗？"]),
 ("unknown",[],["还记得我第二只猫是哪天领养的吗？"]),
 ("change",["排练定在周一。","知道了。"],["改口，排练挪到周四，周一留空。","现在排练是哪天？"]),
 ("resume",["导出卡在最后一步。已校验 315 份文件，只差试开最后一份，不用重导。","校验已结束，我接下来试开最后一份。"],["继续，先说做到哪一步了。"]),
 ("ambiguous",["考虑换会议室，另外还要调整出发时间。","这两件事都要改吗？"],["就改那个。"])]
def main(path,out):
 chats=["oc_"+c[0] for c in cases]
 rows=[]
 with Lab(path,allow=chats) as lab:
    for chat,(key,seed,qs) in zip(chats,cases):
        lab.seed(chat,[(110 if key=="old" else 1,"assistant" if i%2 else "user",x) for i,x in enumerate(seed)])
        if key=="old":
            lab.db.execute("insert into sessions(session_id,role,content) select %s,'user','沿路看花 '||n from generate_series(1,600)n",(sid(chat),))
        if key=="offer":
            lab.db.execute("update sessions set created_at=now()-interval '9 minutes' where session_id=%s",(sid(chat),))
        if seed:lab.boot()
        for q in qs:
            r=lab.ask(chat,q,True)
            rows.append(r)
            print(key,r["state"],[v["text"][:160] for v in r["sent"]],len(r["calls"]),flush=True)
            save(out,dict(rev=lab.revision,options=OPTIONS,model=MODEL,rows=rows))
            if key=="change":lab.boot()
if __name__=="__main__":main(*sys.argv[1:])
