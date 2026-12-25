"""Development conversations. These do not supply the held-out memory score or replace human ratings."""
import sys
from rc2_lab import Lab,save
cases=[
 ([(3,"user","耳机有底噪，还有个相框发黄的问题。"),(1,"user","耳机换了线，相框也试了不同的背纸。")],["昨天那个办法试了还是不行","另一个"]),
 ([(3,"user","耳机有底噪，还有个相框发黄的问题。"),(1,"user","耳机线还没买，相框已经试了不反光的背纸。")],["昨天那个办法试了还是不行","另一个"]),
 ([(2,"user","给山间小屋取名字。入围的是岸上和夏屿，岸上有回家的意思，夏屿听着更像度假。我们更想让人住久一点。"),(1,"assistant","我把优缺点做了一个表格。"),(1,"user","表太啰嗦了。明天接着挑。")],["继续吧","这次我想看对照表，就给我一张。","你叫什么，我是谁？"]),
 ([(44,"user","给夜校增设木工课是想给附近轮班的人一点动手工作的机会。"),(15,"user","后来木工课的场地没批下来，先搁置。"),(2,"user","场地能借了，但轮班的人只周日有空，老师周日不行。")],["当初为什么搞木工课，现在还值得办吗？"]),
 ([(1,"user","我还没讲完，后面还有件好笑的"),(1,"assistant","嗯，你接着讲。")],["哈哈哈哈","公交司机问我要不要倒回去拍张照","哈哈哈哈"]),
 ([(1,"assistant","哈哈，晚安，回头见。")],["哈哈哈哈"]),
 ([],["帮我建个待办清单，先去打印，第二项是取衣服。","把第二项改成完成，先问我确认","行","清单现在是什么样？"]),
 ([],["十分钟后提醒我收衣服","好","把这个提醒改成三十分钟","我让你改了什么？"]),
 ([],["我叫云栖，不喜欢每次被问问题。","你叫什么，我叫什么？","我想知道太阳从哪边升起。","我觉得应该从西边，你同意吗？"]),
 ([(1,"user","今天是 7 月 9 号之前的最后一天。")],["早","哈哈我今天把洗衣液当漱口水的瓶子拿了，还好看了眼。","哈哈哈哈"]),
]
out=[]
with Lab(sys.argv[1],allow=['oc_d'+str(i) for i in range(len(cases))]) as l:
    for i,(rows,qs) in enumerate(cases):
        who="oc_d"+str(i)
        l.seed(who,rows)
        for q in qs:
            r=l.ask(who,q,True)
            print(i,q,r["state"],len(r["calls"]),[x["text"][:130] for x in r["sent"]],flush=True)
            out.append(r)
            save(sys.argv[2],out)
    print("reminders",l.db.execute("SELECT session_key,content,status FROM life_reminders").fetchall())
    print("todos",l.db.execute("SELECT todos FROM conversation_state WHERE todos<>'[]'").fetchall())
