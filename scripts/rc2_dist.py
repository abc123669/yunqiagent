"""Package only explicit lab inputs and git-tracked support files. Never copy HOME or an environment."""
import argparse,hashlib,json,shutil,zipfile,subprocess as sp
from pathlib import Path

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()
def manifest(base,name="SHA256SUMS.txt"):
    files=[p for p in sorted(base.rglob("*")) if p.is_file() and p!=base/name]
    (base/name).write_bytes("".join(f"{digest(f)}  {f.relative_to(base).as_posix()}\n" for f in files).encode())
def zip_folder(base,zpath):
    with zipfile.ZipFile(zpath,"w",zipfile.ZIP_DEFLATED,compresslevel=6) as z:
        for f in sorted(base.rglob("*")):
            if f.is_file():
                z.write(f,f.relative_to(base).as_posix())
    with zipfile.ZipFile(zpath) as z:
        assert z.testzip() is None
def copy_cmd(src,dst):
    dst.write_bytes((src.read_text(encoding="ascii").rstrip()+"\n").encode("ascii").replace(b"\n",b"\r\n"))
def package(exe,rc1,gemini,rc2,rev,dst):
    root=Path(__file__).resolve().parent.parent
    dst=dst.resolve()
    src=root/"scripts"
    for path,label in [(rc1,"712a0ac"),(gemini,"2bfb380a9fd23bcdedccd9824c9b9df630351dc6"),(rc2,rev)]:
        assert path.with_name("LAB_REVISION").read_text().strip().startswith(label)
    sp.run(["git","diff","--exit-code",rev,"HEAD","--","crates","Cargo.toml","Cargo.lock"],cwd=root,check=True)
    app=dst/"Windows-x64"
    local=app/"local"
    kit=dst/"复测工具"
    tests=kit/"scripts"
    for directory in [local,tests]:directory.mkdir(parents=True,exist_ok=False)
    shutil.copyfile(exe,app/"yunqiagent.exe")
    shutil.copyfile(rc2,local/"yunqiagent-lab.exe")
    shutil.copyfile(rc2.with_name("LAB_REVISION"),local/"LAB_REVISION")
    shutil.copyfile(root/"docs/rc2-start.md",app/"先读我.md")
    for name in ("Start-Local.cmd","Check-Local.cmd"):copy_cmd(src/name,app/name)
    for name in ("rc2_trial.py","rc2_lab.py"):shutil.copyfile(src/name,local/name)
    (app/"VERSION.txt").write_text("YunqiAgent Homecoming II / RC2\n"+rev+"\nWindows x64 / GNU / PostgreSQL 036\n",encoding="utf8")
    shutil.copyfile(root/"docs/rc2-diary.md",app/"七日试用.md")
    manifest(app)
    zip_folder(app,dst/"YunqiAgent-RC2-Windows-x64.zip")
    versions={}
    for name,path in [("rc1",rc1),("gemini",gemini),("rc2",rc2)]:
        directory=kit/name
        directory.mkdir()
        shutil.copyfile(path,directory/"yunqiagent.exe")
        shutil.copyfile(path.with_name("LAB_REVISION"),directory/"LAB_REVISION")
        versions[name]=dict(sha256=digest(directory/"yunqiagent.exe"),commit=(directory/"LAB_REVISION").read_text().strip())
    (kit/"binaries.json").write_text(json.dumps(versions,indent=2),encoding="utf8")
    for file in sorted(src.glob("rc2_*")):
        if file.is_file() and file.suffix in (".py",".json",".html",".txt"):shutil.copyfile(file,tests/file.name)
    for name in ("homecoming_loopback.py","homecoming_cases.json","homecoming_pg.py"):shutil.copyfile(src/name,tests/name)
    copy_cmd(src/"Start-Blind-Test.cmd",kit/"Start-Blind-Test.cmd")
    shutil.copyfile(root/"docs/rc2-retest.md",kit/"复测步骤.md")
    manifest(kit)
    zip_folder(kit,dst/"YunqiAgent-RC2-Retest.zip")
    print(json.dumps(versions,indent=2))
if __name__=="__main__":
    parser=argparse.ArgumentParser()
    for name in ("exe","rc1","gemini","rc2"):parser.add_argument(name,type=Path)
    parser.add_argument("rev")
    parser.add_argument("dst",type=Path)
    package(**vars(parser.parse_args()))
