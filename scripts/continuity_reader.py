#!/usr/bin/env python3
"""Blind, offline reader check using captured synthetic YunqiAgent prompts.

Replay the message list unchanged. The reader is NOT connected to an agent,
tool runtime, API key, QQ, or database. Only loopback llama-server is used.
Scores are literal fragment matches, not a semantic or human quality judgement.
"""
import argparse
import hashlib
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
from urllib.error import URLError
from urllib.request import Request, build_opener, ProxyHandler


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--threads", type=int, default=5)
    args = parser.parse_args()
    data = json.loads(args.capture.read_text(encoding="utf-8"))
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    command = [str(args.server.resolve()), "--model", str(args.model.resolve()),
               "--host","127.0.0.1","--port",str(port),"--threads",str(args.threads),
               "--ctx-size","16384","--parallel","1","--reasoning","off",
               "--no-webui","--no-ui-mcp-proxy","--cache-ram","256","--seed","114"]
    report = {
        "model_sha256":hashlib.sha256(args.model.read_bytes()).hexdigest(),
        "capture_sha256":hashlib.sha256(args.capture.read_bytes()).hexdigest(),
        "flags": command[7:], "temperature":0, "max_tokens":96,
        "metric":"all required literal fragments in generated text, none of the forbidden fragments",
        "protocol":"unaltered synthetic messages; no tools executed; no output fed to the agent",
        "runs":{}
    }
    opener=build_opener(ProxyHandler({}))
    url=f"http://127.0.0.1:{port}"
    with tempfile.TemporaryFile() as log:
        server = subprocess.Popen(command,stdout=log,stderr=log)
        try:
            for _ in range(300):
                if server.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read().decode(errors="replace")[-1600:])
                try:
                    with opener.open(url+"/health",timeout=1) as page:
                        if page.status==200:
                            break
                except URLError:
                    threading.Event().wait(.1)
            else:
                raise TimeoutError("reader did not start")
            for name, probes in data.items():
                cases=[]
                for sample in probes:
                    if sample["group"] == "control":
                        continue
                    body=json.dumps(dict(messages=sample["messages"],temperature=0,seed=114,
                                         max_tokens=96,stream=False,cache_prompt=True)).encode()
                    request=Request(url+"/v1/chat/completions",body,
                                    headers={"Content-Type":"application/json"})
                    with opener.open(request,timeout=180) as reply:
                        result=json.load(reply)
                    output=result["choices"][0]["message"]["content"] or ""
                    missing=[x for x in sample["expected"] if x not in output]
                    leaked=[x for x in sample["forbidden"] if x in output]
                    cases.append(dict(case=sample["case"],group=sample["group"],
                                      answer=output,missing=missing,leaked=leaked,
                                      finish_reason=result["choices"][0].get("finish_reason"),
                                      passed=not missing and not leaked))
                    print(name,sample["case"],cases[-1]["passed"],repr(output[:100]),flush=True)
                scores={}
                for group in ["support","quiet"]:
                    choices=[x for x in cases if x["group"]==group]
                    scores[group]=[sum(x["passed"] for x in choices),len(choices)]
                print(name,scores,flush=True)
                report["runs"][name]=dict(scores=scores,cases=cases)
                args.output.write_text(json.dumps(report,indent=2,ensure_ascii=False)+"\n",
                                       encoding="utf-8")
        finally:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__=="__main__":
    main()
