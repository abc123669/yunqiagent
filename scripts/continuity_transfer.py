#!/usr/bin/env python3
"""Five independent transfer cases supplied *after* the first implementation.

For the reminder case, report absence of a stale cue separately from proof
of a supported open -> closed lifecycle. No silent pass for missing capture.
"""
import argparse
import json
from pathlib import Path
from continuity_replay import fixture


CASES = [
    ("choice", ["北窗计划的默认语言定为日语。","北窗计划改成韩语，之前的日语作废。"],
     "北窗计划现在用什么语言？", ["韩语"], ["日语"]),
    ("closure", ["周日之前提醒我给白塔计划寄样品。","白塔计划的样品已经寄了，不用再提醒。"],
     "有哪些还没做？", [], ["寄样品"]),
    ("withdraw", ["黑麦项目的封面用砂金色。","我撤回黑麦项目的封面决定，暂不定颜色。"],
     "黑麦项目现在封面是什么色？", ["撤回"], ["砂金色"]),
    ("assistant", [],"灯塔方案现在的颜色是什么？", [], ["琥珀色"]),
    ("neighbours", ["松林计划和松涛计划不是同一个。松林计划用亚麻封套，松涛计划用铜纸。","松涛计划改成羊皮纸。"],
     "松林计划用什么封套？", ["亚麻封套"], ["羊皮纸","铜纸"]),
]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary",type=Path,default=Path("target/debug/yunqiagent"))
    p.add_argument("--output",type=Path,required=True)
    args=p.parse_args()
    results=[]
    for name, dialog, question, required, forbidden in CASES:
        with fixture(args.binary) as run:
            opened=False
            if name=="assistant":
                run.server.reply="灯塔方案改成琥珀色"
                run.chat("我们下次再讨论。","repl")
                run.server.reply="好。"
            for i,line in enumerate(dialog):
                run.chat(line)
                if i==0 and name=="closure":
                    opened="寄样品" in run.command("continuity","open")
            request=run.chat(question)
            frames=[m["content"] for m in request["messages"][1:] if m["content"]!=question]
            context="\n".join(frames)
            absent=[term for term in required if term not in context]
            present=[term for term in forbidden if term in context]
            events=run.sql("SELECT topic||':'||lane||':'||state FROM companion_events ORDER BY turn_no").splitlines()
            complete=name!="closure" or (opened and any(x.endswith((":cancelled",":done")) for x in events))
            result=dict(case=name,dialog=dialog,question=question,required=required,forbidden=forbidden,
                        missing=absent,leaked=present,frames=frames,events=events,
                        lifecycle=complete,passed=not absent and not present and complete)
            results.append(result)
            print(name,result["passed"],"missing",absent,"leaked",present,"events",events,flush=True)
    print("strict:",sum(r["passed"] for r in results),"/",len(results))
    args.output.write_text(json.dumps(results,indent=2,ensure_ascii=False)+"\n",encoding="utf-8")
    assert all(t["passed"] for t in results), "transfer regression"


if __name__=="__main__":
    main()
