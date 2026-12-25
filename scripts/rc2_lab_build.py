"""Compile a disposable copy of a Git revision for a loopback Feishu HTTP test.
The only source change redirects the API constructor to a numeric loopback port.
No test switch, model, key or callback URL is added to the production binary.
"""
import argparse
import io
import os
from pathlib import Path
import subprocess as sp
import shutil
import zipfile

def build(revision, dst):
    dst=Path(dst).resolve()
    dst.mkdir(parents=True,exist_ok=False)
    rev=sp.check_output(["git","rev-parse","--verify",revision+"^{commit}"]).decode().strip()
    raw=sp.check_output(["git","archive","--format=zip",rev])
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        z.extractall(dst)
    path=dst/"crates/yq-cli/src/main.rs"
    base=path.read_bytes()
    constructor=b'feishu::FeishuApi::new(&app_id, &app_secret)?'
    assert base.count(constructor)==1
    local=b'feishu::FeishuApi::with_base(format!("http://127.0.0.1:{}",std::env::var("RC2_LAB_PORT")?.parse::<u16>()?), &app_id, &app_secret)?'
    path.write_bytes(base.replace(constructor,local))
    env=dict(os.environ)
    # Each variant gets its own workspace artifacts. Never patch checked out sources.
    target=dst.parent/"lab-target"
    env.update(CARGO_TARGET_DIR=str(target))
    sp.run(["cargo","build","--locked","-p","yq-cli"],cwd=dst,env=env,check=True)
    name="yunqiagent"+(".exe" if os.name=="nt" else "")
    shutil.copyfile(target/"debug"/name,dst/name)
    (dst/name).chmod(0o755)
    (dst/"LAB_REVISION").write_text(rev+"\n",encoding="utf8")
    print(dst/name,rev,flush=True)

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("revision")
    p.add_argument("directory")
    a=p.parse_args()
    build(a.revision,a.directory)

