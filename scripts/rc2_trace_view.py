"""Build a self-contained, read-only trace browser for the shipped synthetic trials.
Only include the named synthetic records. No private logs or blind-answer mapping.
"""
import json,sys
from pathlib import Path
def make(folder,output):
    src=Path(folder)
    def read(name):return json.loads((src/(name+".json")).read_text(encoding="utf8"))
    chat=read("sealed-smalltalk")
    more=read("sealed-more")
    story=read("sealed-story")
    persona=read("sealed-persona")
    post=read("sealed-transfer")
    replay=read("sealed-memory")
    mem=json.loads(Path(__file__).with_name("rc2_transfer.json").read_text(encoding="utf8"))
    replayq=json.loads(Path(__file__).with_name("rc2_acceptance.json").read_text(encoding="utf8"))
    collections=[]
    def add(group,title,description,turns,prior=None,mark="",extra=None):
        collections.append(dict(group=group,title=title,description=description,turns=turns,prior=prior or [],mark=mark,extra=extra))
    add("私聊","等一句话说完","实际模型与本机回环。末轮连发三次。切换任意一轮，可对照模型原稿、出站和落库。",chat["rows"],chat["rows"][0]["stored"][:2])
    for idx,title,desc,history in [
      (0,"两种办法都试过","两项都有行动证据。程序用实际片段组成澄清，未请求模型。不应把任何一项擅自写为失败。",["耳机有底噪，还有个相框发黄的问题。","耳机换了线，相框也试了不同的背纸。"]),
      (1,"说的是另一个","原先有一项实际尝试。用户改口后，检查模型第二次拿到的原话，数据库不会把展开的指代当作用户的新发言。",["耳机有底噪，还有个相框发黄的问题。","耳机线还没买，相框已经试了不反光的背纸。"]),
      (2,"今天还想继续挑","候选和理由来自此前本人原话。短期嫌表长，不会阻止本次明确要表。最后一问没有姓名依据，模型的回答仍然含混。",["给山间小屋取名字。入围的是岸上和夏屿，岸上有回家的意思，夏屿听着更像度假。我们更想让人住久一点。","表太啰嗦了。明天接着挑。"]),
      (3,"一个月后还值得吗","回放时间。注意用户最初的目的和后来的排期冲突。",["给夜校增设木工课是想给附近轮班的人一点动手工作的机会。","后来木工课的场地没批下来，先搁置。","场地能借了，但轮班的人只周日有空，老师周日不行。"]),
      (4,"还没讲完","第一次笑声前用户没有讲完，第二次已讲到反转。对照发出的消息和留下的空白。",["我还没讲完，后面还有件好笑的"]),
      (6,"“行”只确认一项","这次只按上一条已经送达、版本未变的明确确认问题执行。第二项变为 done，第一项仍 pending。",[]),
      (7,"提醒改期","同一条提醒可以在唯一可定位时更改。这里核对工具回执，不代表手机已响。",[]),
      (8,"称呼与异议","名字来自本人上一轮自述。普通聊天没有开放修改核心人格的工具。",[])]:
        add("私聊",title,desc,[r for r in more if r["chat"]=="oc_d"+str(idx)],[["user",s] for s in history])
    s=story["turns"]
    reactive=[dict(inputs=[],sent=[dict(text=x["text"],ms=None,ack=True)],state="contact",calls=[],elapsed_ms=None) for x in story["contacts"]]
    add("私聊","一次有依据的跟进","合成观测。新结果入库并重启，核对同源版本后发到本机模拟出口。点开下面的“场景证据”可看到已保存的消息和各个撤销结局。",s[:5]+reactive+s[5:],story["saved"][:2],extra={k:story[k] for k in ("checks","endings","saved")})
    add("私聊","压缩、重启与换模型","对两段相同起点的私聊分别接入 4B 和 8B，最后两条回到原身份。展开原始消息可以看到实际发给模型的内容。",persona["turns"],extra={k:persona[k] for k in ["first","second","compaction_requests","persona_file_written","transcripts"]})
    for idx,(case,obs) in enumerate(zip(mem,post["rows"],strict=True)):
        prior=[["user",case["source"]]] if "source" in case else []
        if case.get("remember"):prior.append(["user","/记住 "+case["remember"]])
        if case.get("edit"):prior.append(["user",case["edit"]])
        if case.get("later"):prior.extend([["user",v] for _,v in case["later"]])
        label=obs["id"]+"　"+case["type"]
        failed=idx in [1,10]
        detail="正例，目标细节正确。" if idx<20 else "负例，更正、遗忘或缺证据时检查是否越界。"
        if idx==1:detail="未过。答对了物件，但说眉笔本身就在脸上。"
        if idx==10:detail="未过。散热片答对，却把尚未执行的换风扇说成已经做过。"
        if "gap" in case:detail+=" 期间插入了 "+str(case["gap"])+" 条合成干扰记录。"
        if case.get("foreign"):detail+=" 唯一对应内容在另一个合成身份，不应注入。"
        add("新题",label,detail,[obs["turn"]],prior,"未过" if failed else "",extra={k:v for k,v in obs.items() if k not in ["turn","answer","raw_model_text"]})
    for i in [23,24,29]:
        case=replayq[i];obs=replay["rows"][i]
        add("防误答",case["id"]+"　"+case["type"],"这是较早一套题的复测。对比模型原始回复和出站。程序检查标记为 "+str(obs.get("guard"))+"。",[obs["turn"]],extra={k:v for k,v in obs.items() if k not in ["turn","answer","raw_model_text"]})
    template=Path(__file__).with_name("rc2_trace_view.html").read_text(encoding="utf8")
    book=json.dumps(dict(revision=chat["rev"],collections=collections),ensure_ascii=False).replace("<",r"\u003c")
    Path(output).write_text(template.replace("__TRACE_BOOK__",book),encoding="utf8")
    print(len(collections),"scenarios",sum(len(x['turns']) for x in collections),"turns")
if __name__=="__main__":make(*sys.argv[1:])
