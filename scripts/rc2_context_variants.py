"""Post-freeze study. Compare duplicates with unlabelled-only and dated-only context on new synthetic histories."""
import sys
from rc2_lab import Lab,infer,save
PAIRS=[
 ("背包拉链只是想换，真正拆下来洗过的是肩带。","背包我动手洗过哪里？"),
 ("木盒只准备上蜡，实际先把划痕磨平了。","木盒的划痕之前怎么处理的？"),
 ("书架还没刷漆，只补了颗螺丝。","书架我真正补了什么？"),
 ("壁灯只说过改线路，已经做的是换掉了灯罩。","壁灯现在换过什么？"),
 ("旧手套的内衬我只打算换，针脚才是补过的。","手套哪里已经补过？"),
 ("我考虑给花盆换土，今天只清洗了托盘。","花盆那边我今天实际洗了什么？"),
 ("取消排队的功能还没开发，给页面加了倒计时。","页面这次具体加的是什么？"),
 ("书脊只是计划重新粘，封面已经擦干净了。","书脊黏好了吗？"),
 ("厨房水龙头只是买了配件，还没有安装。","厨房水龙头的配件装好了吗？"),
 ("我把箱子的轮子修好了，拉杆打算下周处理。","箱子还有哪个位置等着修？"),
 ("集体照最左边站的是彭帆。","集体照最左边是谁？"),
 ("鞋子留在玄关下面第二层。","鞋子具体放在哪一层？"),
 ("红色的灯笼挂在走廊，窗边挂的是黄色的。","走廊挂的灯笼是什么颜色？"),
 ("装裱时我们最后看中了枫木框。","装裱最后选的是什么木框？"),
 ("我的海报习惯用窄边，不喜欢白边留得很多。","我做海报习惯用宽边还是窄边？"),
 ("咖啡馆每逢周一休息。","咖啡馆哪天休息？"),
 ("针线包放在外婆的竹篮里。","针线包在哪？"),
 ("合唱团领队姓冯，管账的姓池。","合唱团管账的人姓什么？"),
 ("做红豆糕我喜欢加桂花。","我做红豆糕喜欢加什么？"),
 ("我把答辩日历用土黄色标出来了。","答辩日历用的哪种颜色？")
]
def run(exe,out):
    rows=[]
    with Lab(exe,allow=[f"oc_probe{i}" for i in range(len(PAIRS))]) as l:
        for i,(fact,question) in enumerate(PAIRS):
            who=f"oc_probe{i}"
            l.seed(who,[(3,"user",fact)])
            turn=l.ask(who,question,True)
            call=turn["calls"][-1]
            messages=call["messages"]
            original=call["reply"]["content"]
            row=dict(id=i+1,fact=fact,q=question,turn=turn,original=original)
            if any(m["role"]=="user" and m["content"]==fact for m in messages[:-1]) and any("回读到的同一会话" in m["content"] for m in messages):
                for label,variant in [
                  ("dated_only",[m for m in messages[:-1] if m["role"]!="user"]+[messages[-1]]),
                  ("original_only",[m for m in messages if not (m["role"]=="system" and "回读到的同一会话" in m["content"])])]:
                    answer,metrics=infer(dict(messages=variant),l.model)
                    row[label]=answer["content"]
                    row[label+"_tokens"]=metrics["prompt_eval_count"]
            print(i+1,original[:74],row.get("dated_only","--")[:74],row.get("original_only","--")[:74],sep=" / ",flush=True)
            rows.append(row)
            save(out,dict(rev=l.revision,observations=rows))
if __name__=="__main__":run(*sys.argv[1:])
