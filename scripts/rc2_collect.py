"""Assemble a shareable evidence snapshot using only the allowlisted synthetic fixtures.
Run from the final source tree. Refreshing this archive does not touch live PG directories or scores.
"""
from pathlib import Path
import json,sys,shutil,re
from rc2_audit_results import audit
from rc2_verify_observation import verify
from rc2_dist import manifest,zip_folder
from rc2_lab import save

def collect(src,dst):
    root=Path(__file__).resolve().parent.parent
    evidence=dst/"证据"
    main=evidence/"记录"
    main.mkdir(parents=True,exist_ok=True)
    # Only generated test evidence; no model/server stderr, databases, HOME, credentials or trials.
    kinds={"transfer","transfer-diagnostic","kit-memory","memory","edges-retry","restore","legacy","story","more","smalltalk","confirmation","privacy","boundaries","limits","blind","book-check","ui","trace-ui","variants","persona","context-diagnostic","report","lab-build","build","fmt","clippy","regression","pg","pg-quiet","cache","jitter","perf","package","kit-check","kit-limits","fault","residence","idle","fault-c","residence-c"}
    pending={"sealed-idle","sealed-fault-c","sealed-residence-c"}
    selected=[p for p in src.glob("sealed-*") if p.name.split(".")[0][7:] in kinds]
    selected.extend([src/"timer-isolation",src/"timer-isolation.exit",src/"timer-isolation.log",src/"rc1-checks.txt"])
    allowed={".md",".csv",".txt",".json",".log",".html",".exit"}
    for p in selected:
        if p.name in pending:continue
        for f in ([p] if p.is_file() else p.rglob("*")):
            if not f.is_file() or f.suffix.lower() not in allowed:continue
            target=main/f.relative_to(src);target.parent.mkdir(parents=True,exist_ok=True)
            shutil.copyfile(f,target)
    snapshot={}
    for name,exe in [("sealed-idle","local/yunqiagent-lab.exe"),("sealed-fault-c","yunqiagent.exe"),("sealed-residence-c","yunqiagent.exe")]:
        origin=src/name
        target=main/name
        target.mkdir(exist_ok=True)
        for trial in range(5):
            original=(origin/"status.json").read_bytes()
            status=json.loads(original)
            csv=(origin/"samples.csv").read_bytes().splitlines(keepends=True)
            if len(csv)>=status.get("samples",0)+1 and (origin/"status.json").read_bytes()==original:break
        else:raise RuntimeError("concurrent observation write; try again")
        (target/"status.json").write_bytes(original)
        (target/"samples.csv").write_bytes(b"".join(csv[:status["samples"]+1]))
        if (origin/"exit.txt").is_file():shutil.copyfile(origin/"exit.txt",target/"exit.txt")
        snapshot[name]=verify(target,dst/"Windows-x64"/exe)
        assert snapshot[name]["hash_matches"] and snapshot[name]["revision"].startswith("a747dbb")
    save(evidence/"observation-snapshot.json",snapshot)
    failures=evidence/"迭代和反例"
    failures.mkdir(exist_ok=True)
    earlier=["holdout-rc2.json","memory-unseen.json","trial-memory.json","ship-acceptance.json","dev-rc1.json","dev-gem.json","dev-p.json","dev-r.json","dev-m.json",
         "dev-ablation.json","context-ablation.json","dev-more-e.json","dev-more-e.log","dev-more-a.json","dev-more-a.log","dev-more-f.json","dev-more-f.log",
         "persona-dev.json","persona-i.json","persona-c.json","story-first.json","story-valid.json","story-turn.json",
         "edges-first.json","edges-locked.json","rc2-boundaries.json","rc2-edges-retry.json","replay-v1.json","retest-early.json","retest-second.json",
         "pg-dev/results.json","pg-dev/feishu__tests__homecoming_feishu_http_model_and_persisted_delivery.log",
         "pg-turnfix/results.json","llm-first.log","final-regression.log","final-regression.exit","receipt-unit.log","receipt-unit-rerun.log",
         "ablate.log","dev-focus.json","roles-dev.json","ground-dev.log","probe-uncertain.json","ship-perf.json","ship-cache.json","ship-jitter/aggregate.json",
         "trial-blind/raw.json","book-rc2/raw.json"]
    for fname in earlier:
        f=src/fname
        if f.is_file():
            target=failures/fname;target.parent.mkdir(parents=True,exist_ok=True)
            shutil.copyfile(f,target)
    for stem in ["rc2_audit_results","rc2_check_book","rc2_verify_observation","rc2_trace_view"]:
        shutil.copyfile(root/"scripts"/(stem+".py"),evidence/(stem+".py"))
    for filename in ["rc2_trace_view.html","rc2_acceptance.json","rc2_transfer.json","rc2_unseen.json","rc2_holdout.json","rc2_frozen_questions.json","rc2_trial_cases.json","rc2_perf.txt"]:
        shutil.copyfile(root/"scripts"/filename,evidence/filename)
    shutil.copyfile(root/"docs/rc2-results.md",evidence/"验收说明.md")
    (evidence/"先读我.txt").write_text("这里有原始版本和盲评映射，请在评分后再打开。\n所有对话均为合成测试。记录目录为本次冻结版本，迭代和反例目录保留早期失败及回放。\n用 python -B rc2_audit_results.py 记录 核对计数、分位数、真实请求和盲评材料。该工具不代替语义评审，不计算用户评分。\n用 python -B rc2_trace_view.py 记录 回看.html 重建对话核对页面。\n长测为打包时快照。实时进度以工作区 evidence 目录下的对应 status.json、samples.csv 和 exit.txt 为准。\n",encoding="utf8")
    summary=audit(main)
    save(evidence/"audit.json",summary)
    for file in evidence.rglob("*"):
        if not file.is_file():continue
        body=file.read_bytes()
        if re.search(rb"(?i)(postgres(?:ql)?://[a-z0-9_]+:[^@\s]{16,}@|(?:ghp_|github_pat_|sk-)[a-z0-9_-]{25,}|-----BEGIN [A-Z ]*PRIVATE KEY-----|Bearer [a-z0-9_.-]{26,})",body):
            raise ValueError(f"Review potential credential before archiving {file.name}")
    manifest(evidence)
    zip_folder(evidence,dst/"YunqiAgent-RC2-Evidence.zip")
    print("verified results",len(list(evidence.rglob("*"))),"entries")
    for k,v in snapshot.items():print(k,v["status"],v["elapsed_seconds"],v.get("rss_p95_mib"),v["qualified"])
if __name__=="__main__":
    collect(Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve())
