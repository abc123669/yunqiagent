"""Controlled model-only source packing and separate large-window simulation.
This is not an end-to-end score or a provider cache measurement.
"""
import json,random,sys,time
from rc2_lab import MODEL,infer,save,OPTIONS

def simulate(size,cap):
    rng=random.Random(51621)
    live=evictions=cost=lost=peak=0
    history=[]
    high=min(int(size*.88),cap)
    low=min(int(size*.65),int(high*.74))
    for i in range(4000):
        n=rng.choice([60,140,400,1900,3400,7100])
        history.append(n)
        live+=n
        if live>high:
            evictions+=1
            cost+=live
            while live>low:live-=history.pop(0)
        cost+=live
        peak=max(peak,live)
        if i>=100 and len(history)<=rng.choice([3,8,16,32,100]):lost+=1
    return dict(size=size,high=high,low=low,events=evictions,estimated_mean_input=cost//4000,
        peak=peak,needs_retrieval=lost,queries=3900)

cases=[
 ("松林","松林工单由晓青负责，备件是47号，周三的提货已取消。","松林工单由谁负责？备件号是多少，周三提货吗？",["晓青","47",["取消","不提","不用","不再","不能"]]),
 ("青屿","青屿工作坊的孩子组只接待13人，成人组19人。不要发短信，除非临时停课。","青屿儿童组人数上限和短信规则是什么？",["13",["停课","停办"],["不","仅","才","除非"]]),
 ("杉木","杉木的首版纸重90克，后来换成了112克；从来没有确认过封面颜色。","杉木的最终纸重和已确认的封面颜色？",["112",["不","没","未","未知"]]),
 ("白河","白河录音只修过底噪，混响方案只是讨论。承诺周四再听第8轨。","白河录音的混响处理了吗？我答应哪天听哪轨？",[["没","未","只是","仅"],"周四",["8","八"]])]
def run(out):
    OPTIONS.update(num_ctx=6144,num_predict=160)
    results=dict(model=MODEL,options=OPTIONS,simulation=[simulate(n,c) for n in (131072,262144,1048576) for c in (10**9,48000)],runs=[])
    for i,(key,fact,q,expected) in enumerate(cases):
        noise=[f"另一个项目{j}的名单变成了{j%30}人，老版本的备件{j}号已发，改为周二再听第5轨。" for j in range(52)]
        noise.insert(6+i*8,fact)
        # Literal selection with a named query, no access to a reference answer.
        for mode in (["dense","full","tail"] if i%2 else ["full","tail","dense"]):
            start=time.perf_counter()
            rows=noise if mode=="full" else noise[-7:]
            if mode=="dense":rows=[r for r in noise[:-7] if key in r]+rows
            packed="\n".join(rows)
            selection_ms=(time.perf_counter()-start)*1000
            ans,metrics=infer({"messages":[{"role":"system","content":"只用记录回答，分清计划、否定和例外。没有证据就直说，不猜。"},{"role":"user","content":packed+"\n"+q}]},MODEL)
            text=ans.get("content","")
            missing=[e for e in expected if not any(v in text for v in ([e] if isinstance(e,str) else e))]
            results["runs"].append(dict(case=key,mode=mode,selection_ms=round(selection_ms,4),answer=text,missing=missing,**metrics))
            print(key,mode,text[:100],flush=True)
            save(out,results)
if __name__=="__main__":run(*sys.argv[1:])
