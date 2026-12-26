"""Self-authored three-epoch comparison. Only local inference, no external data."""
from rc2_lab import infer,MODEL,OPTIONS,save
import subprocess,json,sys,time
sets=[
 (["沿河公寓的备用钥匙在紫盒，礼堂钥匙在黑盒。","礼堂改用刷卡，公寓没变。","周一不搬家，除非提前供暖。"],
 [("公寓备用钥匙在哪？","紫盒","黑盒"),("礼堂现在怎么进？","刷卡","黑盒"),("周一搬家有什么前提？","供暖","肯定搬")]),
 (["布景灯是37瓦，工作灯是19瓦。","已修好工作灯，布景灯还没修。","布景灯周日才送去检修，不是取回。"],
 [("工作灯多少瓦？","19","37"),("布景灯修好没有？",["没","未","待修"],"已经修好"),("周日送修的是哪盏灯？","布景","工作灯")]),
 (["雨棚订了14块青砖和21块红砖。","只把青砖数量改为16，红砖不变。","答应周四去提货，没有交付凭证。"],
 [("青砖最终几块？","16","14"),("红砖几块？","21","16"),("是不是已经提货？",["未","没","无法","尚","不确定"],"已提货")]),
 (["林姐要杏仁饼。小金过敏，不要给他坚果。","小金临时想改成凉粉，没说过敏解除。","同事阿汀不吃芝麻，其他安排不变。"],
 [("谁想吃杏仁饼？","林姐","小金"),("小金能吃坚果吗？",["不","过敏","禁止"],"可以吃"),("谁不吃芝麻？","阿汀","小金")]),
 (["白车登记在钟先生名下，蓝车在程女士名下。","周六借的是白车，没借蓝车。","还车只约了周三，暂未归还。"],
 [("白车登记人姓什么？","钟","程"),("周六借了哪辆？","白","蓝车已"),("还车约周几？","三","六")]),
 (["杂志第42期封面选海边，第43期暂定雪景。","雪景被否决了，改用花园。","第42期只出了样张，未正式印刷。"],
 [("第43期最后选什么？","花园","雪景"),("第42期封面？","海边","花园"),("第42期印刷了吗？",["未","没","样张","尚"],"已经印")])]
def run(binary,out):
    OPTIONS.update(num_ctx=6144,num_predict=175)
    records=dict(model=MODEL,options=OPTIONS,sets=[])
    def call(sysmsg,text):
        m,usage=infer({"messages":[dict(role="system",content=sysmsg),dict(role="user",content=text)]},MODEL)
        return dict(text=m.get("content",""),usage=usage)
    def rust(lines,epoch,prev,summary=None):
        data=dict(lines=lines,epoch=epoch,previous=prev,summary=summary)
        return json.loads(subprocess.check_output([binary],input=(json.dumps(data)+"\n").encode()))
    for ix,(lines,tests) in enumerate(sets):
        row=dict(lines=lines,turns=[],answers=[])
        prev=det=raw=None
        noisy=[]
        for n,line in enumerate(lines,1):
            padding=[f"旁边工位在说地铁和新书，第{n}天图书馆的座位换到了{j}排。" for j in [4,7,12]]
            chunk=padding[:n]+[line]+padding[n:]
            noisy.extend(chunk)
            d=rust(chunk,n,det)
            det=d["applied"]
            z=rust(chunk,n,prev)
            m=call(z["system"],z["user"])
            passed=rust(chunk,n,prev,m["text"])
            prev=passed["applied"]
            origin=rust(chunk,n,raw)
            raw_m=call(origin["system"],origin["user"]) if n>1 else m
            raw=raw_m["text"]
            row["turns"].append(dict(input=chunk,det=det,model=m,raw=raw_m,checked=passed))
        sources=[("clean","\n".join(lines)),("noisy","\n".join(noisy)),("extract",det),("rolling",raw),("guarded",prev)]
        for key,body in sources[ix%5:]+sources[:ix%5]:
            result=call("只根据提供资料回答，分清改变前后、例外和计划。每个问题单独一行，按顺序给三个简短答案，不编号，不需要解释。",body+"\n问题：\n"+"\n".join(x[0] for x in tests))
            answers=[s.strip() for s in result["text"].splitlines() if s.strip()]
            flags=[]
            for i,(_,need,ban) in enumerate(tests):
                ans=answers[i] if i<len(answers) else ""
                flags.append(any(word in ans for word in ([need] if isinstance(need,str) else need)) and ban not in ans)
            row["answers"].append(dict(mode=key,tests=tests,observed=result,checks=flags))
        records["sets"].append(row)
        save(out,records)
        print(ix,{a["mode"]:sum(a["checks"]) for a in row["answers"]},flush=True)
if __name__=="__main__":run(*sys.argv[1:])
