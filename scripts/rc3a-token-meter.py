"""Measure only synthetic text against a loopback Ollama chat template.

Run from a source checkout with Python 3.10+, rustc and a locally installed
model. No credentials, private chats or evaluation sets are used.
"""

from pathlib import Path
from urllib.request import Request, ProxyHandler, build_opener
import argparse, hashlib, json, os, subprocess, tempfile

BASE = "http://127.0.0.1:39271"
OPENER = build_opener(ProxyHandler({}))
CASES = {
    "template": "",
    "everyday": "今天看了楼下图书馆的公告，借书时间比以前多半小时。周四想和朋友去河边散步，如果下雨就改到周末。"
    * 14,
    "names": "宓宸、虢澄与瓯璟佑在龘嵘巷访谈焱犇，禤昀郗、阚郁歆和瞿霁莳随后赶到。" * 9,
    "rust": 'worker.rs:118 | let ack = store.read("task.db").await?; // 写入后核对回执，避免重复提交\n'
    * 14,
    "tool": json.dumps(
        [
            {
                "id": f"call_{i:02d}-8f42-48fa-a0e2-148390215050",
                "function": {
                    "name": "find_event",
                    "arguments": {"days": 180, "kind": "history", "until": "2026-11-02"},
                },
            }
            for i in range(8)
        ],
        separators=(",", ":"),
    ),
    "digest": "".join(
        f"2026-10-17T03:02:{i:02d}.450Z " + hashlib.sha256(str(i).encode()).hexdigest() + "\n"
        for i in range(16)
    ),
    "english": "After the restore, verify the active environment and compare the new failure with the prior trace. "
    * 12,
    "symbols": "[🍒🌸] {Δt=18μs} @svc/λ :: retry()?; └─ ⚠️ 例外不能被吞掉\n" * 12,
}


def measure(model, text):
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": text}],
        "stream": False,
        "think": False,
        "options": {
            "num_ctx": 4096,
            "num_thread": 2,
            "temperature": 0,
            "seed": 17,
            "num_predict": 1,
        },
    }
    req = Request(
        BASE + "/api/chat", json.dumps(payload).encode(), {"Content-Type": "application/json"}
    )
    with OPENER.open(req, timeout=180) as r:
        resp = json.load(r)
    return resp["prompt_eval_count"]


def estimates():
    src = (Path(__file__).resolve().parents[1] / "crates/yq-core/src/compaction.rs").read_text(
        encoding="utf8"
    )
    fn = src[src.index("pub fn estimate_text_tokens") : src.index("/// 估算单条消息")]
    with tempfile.TemporaryDirectory() as t:
        exe = Path(t) / ("estimate.exe" if os.name == "nt" else "estimate")
        file = Path(t) / "measure.rs"
        table = (
            Path(__file__).resolve().parents[1] / "crates/yq-core/src/compaction/gb2312-level1.txt"
        )
        fn = fn.replace("compaction/gb2312-level1.txt", table.as_posix())
        file.write_text(
            fn
            + '\nfn main() {let s=std::io::read_to_string(std::io::stdin()).unwrap();println!("{}", estimate_text_tokens(&s));}',
            encoding="utf8",
        )
        subprocess.run(["rustc", "--edition=2024", file, "-o", exe], check=True)
        return {k: int(subprocess.check_output([exe], input=s.encode())) for k, s in CASES.items()}


def legacy(s):
    c = sum(
        any(
            lo <= ord(ch) <= hi
            for lo, hi in [
                (0x3000, 0x303F),
                (0x3400, 0x4DBF),
                (0x4E00, 0x9FFF),
                (0xF900, 0xFAFF),
                (0xFF00, 0xFFEF),
                (0x20000, 0x2A6DF),
            ]
        )
        for ch in s
    )
    return (c * 7 + 9) // 10 + ((len(s) - c) * 28 + 99) // 100


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("result", type=Path)
    p.add_argument("--model", default="rafw007/qwen35-claude-coder:4b")
    p.add_argument(
        "--reuse",
        action="store_true",
        help="reuse saved Ollama counts while adjusting the estimator",
    )
    a = p.parse_args()
    fingerprint = hashlib.sha256(json.dumps(CASES).encode()).hexdigest()
    report = {"model": a.model, "cases": fingerprint, "samples": {}}
    if a.reuse:
        report = json.loads(a.result.read_text())
        if report["cases"] != fingerprint or report["model"] != a.model:
            raise ValueError("different inputs")
    else:
        for name, s in CASES.items():
            actual = measure(a.model, s)
            print(name, actual, flush=True)
            report["samples"][name] = {"chars": len(s), "prompt": actual, "legacy": legacy(s)}
            a.result.write_text(json.dumps(report, indent=2))
    for name, est in estimates().items():
        row = report["samples"][name]
        row["content"] = row["prompt"] - report["samples"]["template"]["prompt"]
        row["estimate"] = est
    a.result.write_text(json.dumps(report, indent=2))
