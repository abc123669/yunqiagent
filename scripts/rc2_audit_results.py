"""Verify the frozen synthetic trial files offline. Never calculates or invents blind user ratings."""
import hashlib
import json
import math
from pathlib import Path
import re
import sys
from rc2_check_book import check as check_book

def digest(src):
    return hashlib.sha256(src.read_bytes()).hexdigest()

def load(root,name):return json.loads((root/(name+".json")).read_text(encoding="utf8"))

def audit(root):
    read=lambda name:load(root,"sealed-"+name)
    review=read("transfer")
    code=review["rev"]
    assert code=="a747dbbddd65ace3211e030cc11f9882b87a5997"
    assert review["corpus_sha256"]=="3889c134f7d890ef78cca50cb99fbc6c64483d5eba6894db25b61b2d438d3721"
    rows=review["rows"]
    assert [x["id"] for x in rows]==[f"P{i:02}" for i in range(1,21)]+[f"N{i:02}" for i in range(1,11)]
    for r in rows:
        turn=r["turn"];calls=turn["calls"]
        assert turn["client_visible"] is None and turn["state"]=="accepted" and not r.get("guard")
        assert len(calls)==1 and calls[0]["metrics"]["eval_count"]>0 and calls[0]["reply"]["content"]==r["answer"]
        assert r["excluded_from_context"] and r["excluded_from_answer"]
        assert len(turn["sent"])==1 and turn["sent"][0]["ack"] and turn["sent"][0]["text"]==r["answer"]
        if r["id"].startswith("P"):assert r["expected_retrieved"] and r["expected_injected"] and r["expected_context"] and r["expected_answer"]
    data=read("perf")
    assert data["revisions"]["RC2"]==code and data["revisions"]["RC1"].startswith("712a0ac")
    assert data["controls"]["clock"] and data["model"]==review["model"] and data["options"]==review["parameters"]
    summary={};keys={}
    for name in ["RC1","RC2"]:
        items=[r for r in data["rows"] if r["version"]==name and r["kind"]=="chat"]
        assert len(items)==100
        keys[name]=[(r["index"],r["input"]) for r in items]
        assert len(set(keys[name]))==100
        assert all(r["client_visible"] is None and r["ok"] and r["sent"] for r in items)
        info=data["summary"][name]
        for field in ["first_valid_ms","last_ack_ms","settled_ms","round_observed_ms","prompt_tokens","output_tokens"]:
            vals=sorted(r[field] for r in items)
            for key,p in [("p50",.50),("p95",.95)]:
                assert info[field][key]==round(vals[math.ceil(p*len(vals))-1],2)
        assert sum(r["front_calls"]==1 for r in items)==info["single_generation"]
        cache=read("cache")["summary"][name]
        assert sum(r["prompt_tokens"] for r in items)==cache["prompts"]==cache["evaluated"]+cache["cache_reused"]
        assert cache["calls"]==cache["explicit_runner_match"]==sum(r["front_calls"] for r in items)
        summary[name]=info
    assert keys["RC1"]==keys["RC2"]
    assert summary["RC2"]["single_generation"]>=95
    for field,p in [("first_valid_ms","p95"),("round_observed_ms","p95"),("prompt_tokens","p50"),("prompt_tokens","p95")]:
        assert summary["RC2"][field][p]<=1.1*summary["RC1"][field][p]
    cases={}
    for name,count in [("story",21),("confirmation",10),("privacy",24),("edges-retry",21),("restore",9),("limits",8)]:
        d=read(name)
        assert len(d["checks"])==count and all(d["checks"].values())
        if "revision" in d:assert d["revision"]==code
        cases[name]=count
    residual=read("limits")["known_residual"]["unlinked_restatement_reached_model"]
    assert residual
    assert read("boundaries")["checks"]["direct"] is False
    reg=(root/"sealed-regression.log").read_text(encoding="utf8")
    groups=re.findall(r'test result: .*? (\d+) passed; (\d+) failed; (\d+) ignored;',reg)
    totals=[sum(map(int,z)) for z in zip(*groups)]
    assert totals==[1465,0,53]
    pg=read("pg-quiet/results")
    assert len(pg)==51 and all(r["passed"] for r in pg)
    assert len({r["test"] for r in pg})==51
    assert [x["test"] for x in read("pg/results") if not x["passed"]]==["hub_integration_tests::hub_cli_commands_against_real_database"]
    for name in ["fmt","clippy","build","lab-build","pg-quiet","regression","restore","perf","cache","persona","package","kit-check","kit-limits","ui","trace-ui","transfer","privacy","story","edges-retry","confirmation","jitter","limits"]:
        assert (root/f"sealed-{name}.exit").read_text().strip()=="0",name
    assert read("persona")["compaction_requests"]>=1 and not read("persona")["persona_file_written"]
    assert read("persona")["first"]!=read("persona")["second"]
    assert len(read("context-diagnostic")["runs"])==8 and len(read("variants")["observations"])==20
    assert len(load(root,"timer-isolation/results"))==4 and len(read("jitter/blocks"))==8
    return dict(revision=code,workspace=totals,db_rerun=51,checks=cases,
        held_out=dict(positive_phrases=20,strict_manual_exceptions=["P02","P11"],manual_positive=18,manual_negative=10,
              grading="manual semantic review in rc2-results.md; mechanical tests verify trace integrity only"),
        blind=check_book(root/"sealed-blind"),perf=summary,remaining_issues=["unlinked paraphrase reached generator","loaded run exceeded 2 time limits","real client, natural contacts and long-term experience not verified here"])
if __name__=="__main__":
    root=Path(sys.argv[1]).resolve()
    results=audit(root)
    print(json.dumps(results,indent=2,ensure_ascii=False))
