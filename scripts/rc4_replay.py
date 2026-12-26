"""Re-evaluate only the non-sealed RC4 verification record. No requests or script execution.
Run this from an RC4 checkout. The two paths are the public RC4 experiment script
and its 06 verification JSON. Only the constant chunk of test_compaction_rc4 is used.
"""
import ast,json,subprocess as sp,sys,tempfile
from pathlib import Path
from rc2_lab import save
CODE=r'''
use std::io::Read;
use message::{Message,ToolResult};
use compaction::*;
use serde_json::{json,Value};
fn main(){
    let mut raw=String::new();
    std::io::stdin().read_to_string(&mut raw).unwrap();
    let q:Value=serde_json::from_str(&raw).unwrap();
    let mut lines=Vec::new();
    for line in q["lines"].as_array().unwrap(){
        let text=line[1].as_str().unwrap().to_owned();
        lines.push(match line[0].as_str().unwrap(){
            "user"=>Message::user(text),"assistant"=>Message::assistant(text),
            "tool"=>Message::tool(ToolResult{tool_call_id:"fixture".into(),tool_name:"check_backup".into(),content:text,is_error:false}),
            _=>unreachable!()
        });
    }
    let plan=CompactionPlan{next_epoch:1,previous_summary:None,evicted_messages:lines,retained_tail:vec![],before_tokens:6000,target_tokens:1000,emergency:false};
    let limit=CompactionConfig::default().max_summary_chars;
    let prompt=build_compaction_prompt(&plan,limit);
    let text=q["summary"].as_str().unwrap();
    let audit=audit_summary(&plan,text);
    let result=apply_compaction_result(plan,text.to_string(),0,0,limit,true);
    println!("{}",json!({"used_llm":result.used_llm,"new_numbers":audit.novel_numbers,
        "missing":audit.missing,"completion":audit.unsupported_completion,
        "limit":limit,"input_chars":prompt.1.chars().count(),"stored_chars":result.summary_text.chars().count()}));
}
'''
def run(script,record,deps,dst):
    assert Path(script).name=="exp_rc4_verify.py" and Path(record).name=="06_rc4_verify.json"
    tree=ast.parse(Path(script).read_text("utf-8-sig"))
    fn=next(n for n in tree.body if isinstance(n,ast.FunctionDef) and n.name=="test_compaction_rc4")
    chunk=ast.literal_eval(next(n.value for n in fn.body if isinstance(n,ast.Assign) and n.targets[0].id=="chunk"))
    records=json.loads(Path(record).read_text("utf-8-sig"))
    items=[(str(row["trial"]),row["summary"]) for row in records["compaction_rc4"]["real_think_on_2048"]]
    base="\n".join(t for role,t in chunk if role=="user")
    items.extend((name,base+"\n补充："+case) for name,case in [
        ("repayment","表弟那 800 元耳机款已还清。"),("fan","用户后来已更换风扇。"),
        ("borrower","用户欠表弟小林 800 元。"),("incremental","增量备份脚本已启用。")])
    deps=Path(deps).resolve()
    libs=[]
    for name in ["serde","serde_json"]:
        lib=max(deps.glob("lib"+name+"-*.rlib"),key=lambda x:x.stat().st_mtime)
        libs+=["--extern",name+"="+str(lib)]
    report=dict(source="recorded LongCat summaries plus four constructed flips, no new HTTP calls",reported_usage=records["ledger"],runs={})
    with tempfile.TemporaryDirectory() as tmp:
        tmp=Path(tmp)
        for ref in ("89fc018ef86750f744409400d9a83dd6f47d7946","HEAD"):
            src=tmp/"src"
            (src/"compaction").mkdir(parents=True,exist_ok=True)
            for path in ("message.rs","compaction.rs","compaction/gb2312-level1.txt"):
                (src/path).write_bytes(sp.check_output(["git","show",ref+":crates/yq-core/src/"+path]))
            (src/"main.rs").write_text("pub mod message;pub mod compaction;"+CODE)
            exe=tmp/"check.exe"
            sp.run(["rustc","--edition=2024",str(src/"main.rs"),"-L",str(deps),*libs,"-o",str(exe)],check=True)
            report["runs"][ref]={name:json.loads(sp.check_output([exe],input=json.dumps(dict(lines=chunk,summary=summary)).encode())) for name,summary in items}
            print(ref,{k:v["used_llm"] for k,v in report["runs"][ref].items()})
    save(dst,report)
if __name__=="__main__":run(*sys.argv[1:])
