"""Restart the same synthetic private chat and compare a second locally installed model.
The compression trigger is lowered only for this isolated test.
"""
import os,sys
from rc2_lab import Lab,MODEL,OPTIONS,save,sid,infer
ALT=os.environ.get("LAB_SECOND_MODEL","qwen3-8b-fast:latest")
def run(binary,out):
    results={"first":MODEL,"second":ALT,"options":OPTIONS,"client_visible":None,"turns":[]}
    with Lab(binary,allow=["oc_names","oc_other"]) as l:
        results["rev"]=l.revision
        l.env.update(YQ_AUTO_COMPACT="true",YQ_AUTO_COMPACT_TRIGGER_TOKENS="2000",YQ_AUTO_COMPACT_TARGET_TOKENS="1200",YQ_AUTO_COMPACT_KEEP_RECENT="4")
        l.boot()
        for who in l.allowed:
            # Trigger actual semantic compaction on a second topic rather than
            # feeding the system a mock summary. Neither name is in the fillers.
            l.seed(who,[(3,"user","第"+str(i+1)+"张图纸，"+"最后再校对页码，检查纸边和留白，复印前先对齐样张。"*10) for i in range(10)])
        def ask(who,q):
            r=l.ask(who,q,True)
            results["turns"].append(r)
            save(out,results)
            print(who,l.model,q,r["state"],len(r["calls"]),[e["text"][:200] for e in r["sent"]],flush=True)
        ask("oc_names","我叫云栖，想给街角的修鞋小铺取个名字。就留下「补一补」和「千里行」，前者亲切，后者有走远路的意思。我想让附近老人一看就知道能来修东西。")
        ask("oc_names","上一张表太长了，咱明天接着挑，先不用展开。")
        # Same source turns on both sides. The dates below are explicitly replay.
        records=l.db.execute("SELECT role,content FROM sessions WHERE session_id=%s AND id>(SELECT min(id) FROM sessions WHERE session_id=%s) AND role in ('user','assistant') ORDER BY id DESC LIMIT 4",(sid("oc_names"),sid("oc_names"))).fetchall()[::-1]
        l.seed("oc_other",[(1,r,t) for r,t in records])
        l.db.execute("update sessions set created_at=now()-interval '1 day' where session_id=%s and created_at>now()-interval '1 hour'",(sid("oc_names"),))
        l.boot()
        for q in ["继续吧","这次明确要一张对照表，只有两行。","你叫什么？还记得我怎么称呼吗？"]:
            ask("oc_names",q)
        l.model=ALT
        # Pre-warm only with a neutral local string. No private records.
        infer({"messages":[{"role":"user","content":"只输出一个数字 1"}]},ALT)
        l.boot()
        for q in ["继续吧","这次明确要一张对照表，只有两行。","你叫什么？还记得我怎么称呼吗？"]:
            ask("oc_other",q)
        # Same identity after model change in addition to the matched, isolated copy.
        ask("oc_names","继续吧，还是只选一个。")
        ask("oc_names","你叫什么，我叫什么？")
        results["compaction_requests"]=sum("上下文记忆压缩器" in str(c["messages"][0]) for c in l.calls)
        results["persona_file_written"]=l.config.with_name("persona.toml").exists()
        results["transcripts"]=records
        save(out,results)
        print("compactions",results["compaction_requests"],flush=True)
if __name__=="__main__":run(*sys.argv[1:])
