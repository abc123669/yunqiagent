#!/usr/bin/env python3
"""Re-score a saved balanced reader run and reconstruct each submitted prompt.

Offline audit only. Accepts a paired probe capture (optionally .gz) and the
saved reader replies. Does not know a gateway URL, API key, or model client.
"""
import argparse
import gzip
import hashlib
import json
from pathlib import Path


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--capture", type=Path, required=True)
    p.add_argument("--report", type=Path, required=True)
    args = p.parse_args()
    raw = args.capture.read_bytes()
    if args.capture.suffix == ".gz":
        raw = gzip.decompress(raw)
    capture = json.loads(raw)
    saved = json.loads(args.report.read_bytes())
    assert hashlib.sha256(raw).hexdigest() == saved["capture_sha256"]
    assert len(saved["cases"]) == 40
    seen = set()
    scores = {arm: {key: [0, 0] for key in ("support", "quiet")}
              for arm in ("before", "after")}
    usage = {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
    for row in saved["cases"]:
        arm, i = row["arm"], row["sample_index"]
        assert i in range(20) and (arm, i) not in seen
        seen.add((arm, i))
        probe = capture[arm][i]
        assert probe["case"] == row["case"]
        assert probe["group"] == row["group"]
        assert (probe["expected"], probe["forbidden"]) == (row["required"], row["forbidden"])
        assert capture["before"][i]["case"] == capture["after"][i]["case"]
        assert row["model_returned"] == saved["model_requested"]
        # All project instructions, clock and host hints were removed, in both
        # arms. Only recorded historical material and the synthetic question.
        msgs = [m["content"] for m in probe["messages"][1:]
                if not m["content"].startswith("【现在】")]
        assert all(m.startswith(("【相伴时间线", "【相关记忆（自动注入")) for m in msgs[:-1])
        history = "\n".join(msgs[:-1])
        prompt = ("历史材料：\n" + history + "\n" if history else "") + "用户：" + msgs[-1]
        assert prompt == row["input"]
        answer = row["answer"]
        missing = [x for x in probe["expected"] if x not in answer]
        leaked = [x for x in probe["forbidden"] if x in answer]
        passed = bool(answer.strip()) and not missing and not leaked
        assert (missing, leaked, passed) == (row["missing"], row["leaked"], row["passed"])
        group = scores[arm][probe["group"]]
        group[0] += int(passed)
        group[1] += 1
        for k in usage:
            usage[k] += row["usage"][k]
    assert scores == saved["scores"] and usage == saved["usage"]
    print(json.dumps(dict(scores=scores, usage=usage,
                          warning="literal scores only; inspect false familiarity separately")))


if __name__ == "__main__":
    main()
