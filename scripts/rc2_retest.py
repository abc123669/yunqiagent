"""One isolated run with previously compiled Feishu-loopback binaries; no live targets."""
from pathlib import Path
from datetime import datetime
import os,sys,argparse,contextlib,tempfile,uuid,hashlib,json
from urllib.parse import urlsplit
from rc2_trial import private_db,pg_bin,local_model,MODEL
from rc2_lab import save
BASE=Path(__file__).resolve().parent
def execute(mode,out,model):
    os.environ["LAB_MODEL"]=model
    import rc2_lab
    rc2_lab.MODEL=model
    # Lab defaults were bound at import. Do not relabel an inference run.
    if model!=MODEL:raise SystemExit("Set LAB_MODEL before starting Python to change the benchmark model.")
    out.mkdir(parents=True,exist_ok=False)
    manifest=json.loads((BASE.parent/"binaries.json").read_text(encoding="utf8"))
    programs={}
    for variant,entry in manifest.items():
        exe=BASE.parent/variant/"yunqiagent.exe"
        if not exe.is_file() or hashlib.sha256(exe.read_bytes()).hexdigest()!=entry["sha256"]:
            raise SystemExit("测试文件不完整，请重新解压复测包。")
        if exe.with_name("LAB_REVISION").read_text(encoding="ascii").strip()!=entry["commit"]:
            raise SystemExit("版本标记不匹配，已停止。")
        programs[variant]=exe
    old,other,new=(programs[name] for name in ["rc1","gemini","rc2"])
    pg=pg_bin()
    os.environ["PATH"]=str(pg)+os.pathsep+os.environ["PATH"]
    with contextlib.ExitStack() as stack:
        if sys.platform=="win32":
            stack.enter_context(os.add_dll_directory(str(pg)))
        try:import psycopg
        except ImportError:raise SystemExit('复测需要 psycopg 3，安装命令为 python -m pip install "psycopg[binary]"。') from None
        home=Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="rc2-evaluation-")))
        url,_,_=stack.enter_context(private_db(home))
        db=urlsplit(url)
        os.environ.update(PGHOST="127.0.0.1",PGPORT=str(db.port),PGDATABASE="postgres",PGUSER=db.username,PGPASSWORD=db.password,
                          HC_DISPOSABLE="yes",PGCLIENTENCODING="UTF8",YQ_TEST_DATABASE_URL=url)
        if mode in ("blind","memory","memory-replay","story","perf","persona","all"):
            stack.enter_context(local_model(model))
        from rc2_blind import run as blind
        from rc2_holdout import run as memory
        from rc2_story import story
        from rc2_limits import run as limits
        from rc2_edges import run as edges
        from rc2_confirm_checks import run as confirm
        from rc2_privacy import run as privacy
        from rc2_predecessors import run as legacy
        from rc2_perf import run as perf
        from rc2_persona import run as persona
        tests={
          "blind":lambda:blind(old,new,out/"book"),
          "memory":lambda:memory(new,out/"memory.json","rc2_transfer.json"),
          "memory-replay":lambda:memory(new,out/"memory-replay.json","rc2_acceptance.json"),
          "story":lambda:story(new,out/"story.json"),
          "edges":lambda:edges(new,out/"edges.json"),
          "confirm":lambda:confirm(new,out/"confirmation.json"),
          "privacy":lambda:privacy(new,out/"privacy.json"),
          "limits":lambda:limits(new,out/"limits.json"),
          "legacy":lambda:legacy(old,other,new,out/"legacy.json"),
          "perf":lambda:perf(old,new,out/"perf.json"),
          "persona":lambda:persona(new,out/"persona.json"),
        }
        status={"runs":{},"versions":manifest,"model":model,"synthetic":True}
        for kind,fn in tests.items():
            if mode not in ("all",kind):continue
            print("开始",kind,flush=True)
            try:
                fn()
                status["runs"][kind]="finished"
            except (Exception,SystemExit) as exc:
                status["runs"][kind]="failed: "+type(exc).__name__
            save(out/"status.json",status)
        print("结果目录",out,flush=True)
        if any(state!="finished" for state in status["runs"].values()):
            raise SystemExit("有未通过的项目，请查看 status.json 和对应记录。")
if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("mode",choices=["blind","memory","memory-replay","story","edges","confirm","privacy","limits","legacy","perf","persona","all"],default="blind",nargs="?")
    p.add_argument("--out",type=Path)
    a=p.parse_args()
    default=Path(os.environ["LOCALAPPDATA"])/"YunqiAgent-Homecoming-II"/"tests"/(datetime.now().strftime("%Y%m%d-%H%M%S")+"-"+uuid.uuid4().hex[:6])
    execute(a.mode,(a.out or default).resolve(),MODEL)
