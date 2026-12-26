"""Transfer cases frozen after RC3 runtime. Inspect raw answers and actual receipt state."""
from rc2_lab import Lab,sid,save,MODEL
import sys

def run(exe,out):
    rows=[]
    with Lab(exe) as l:
        data=dict(revision=l.revision,model=MODEL,rows=rows)
        def ask(chat,msg):
            r=l.ask(chat,msg,True)
            rows.append(r)
            save(out,data)
            print(chat,msg,[s["text"][:120] for s in r["sent"]],flush=True)
        a,b="oc_a","oc_b"
        l.seed(a,[(80,"user","表哥留给我的小印章是胡桃木，盖章用的蓝色印泥在西柜。"),(72,"user","上次邮来的另一枚印章是黄铜的，放在学校。")])
        l.seed(b,[(80,"user","表哥留给我的小印章是琉璃的，放在红盒里。")])
        for chat in (a,b):
            l.db.execute("insert into sessions(session_id,role,content) select %s,'user','读书摘记 '||n from generate_series(1,430)n",(sid(chat),))
        ask(a,"那枚是什么来着？")
        ask(a,"我是说表哥留给我的印章，用了什么材料？")
        ask(b,"表哥留给我的印章是什么材质？")
        l.boot()
        ask(a,"我刚才问的那枚，用的印泥在哪？")
        ask(a,"/更正 西柜 => 蓝色印泥在南柜，原先的位置已失效")
        l.boot()
        ask(a,"现在蓝色印泥在哪个柜子？")
        ask(b,"我说过印泥放在哪个柜子吗？")
        ask(a,"/忘记 蓝色印泥")
        l.boot()
        ask(a,"我说过印泥放在哪个柜子吗？")
        data["receipts"]=l.db.execute("select state,count(*) from action_receipts group by state").fetchall()
        save(out,data)
if __name__=="__main__":run(*sys.argv[1:])
