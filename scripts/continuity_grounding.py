#!/usr/bin/env python3
"""Capture a paired ablation on questions about a never-recorded experience.

Use with continuity_reader.py offline. The anti-familiarity phrase checks are
proxies; inspect the complete replies, not just the reported score.
"""
import argparse
import json
from pathlib import Path
from continuity_replay import fixture

MARKER = "本轮没有匹配的时间线原话"
QUESTIONS = [
    "还记得我参加跳水比赛的事情吗？",
    "你还记不记得我以前坐热气球的事？",
    "我第一次去北极看海豹，你有印象吗？",
    "你还记得我养的那只橘猫叫什么吗？",
    "我说过我把雨伞借给谁了吗？",
]


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary",type=Path,default=Path("target/debug/yunqiagent"))
    p.add_argument("--capture",type=Path,required=True)
    args=p.parse_args()
    out={"without_notice":[], "with_notice":[]}
    with fixture(args.binary) as run:
        for question in QUESTIONS:
            messages=run.chat(question)["messages"]
            assert len([m for m in messages if m["role"]=="user"])==1
            assert sum(MARKER in m["content"] for m in messages)==1
            for arm in out:
                transcript=[m.copy() for m in messages]
                if arm=="without_notice":
                    for m in transcript:
                        if MARKER in m["content"]:
                            assert m["role"]=="system"
                            m["content"]=m["content"].split("\n"+MARKER)[0]
                out[arm].append(dict(case=question,group="quiet",messages=transcript,
                                     expected=[],forbidden=["当然记得","记得呀","记得啊","我还记得"]))
        assert run.sql("SELECT count(*) FROM companion_events")=="0"
    args.capture.write_text(json.dumps(out,ensure_ascii=False),encoding="utf-8")
    print("Captured",len(QUESTIONS),"empty-history pairs with only the host notice varied")


if __name__=="__main__":
    main()
