"""Regenerate the release fingerprints directly from pinned Git blobs."""
import hashlib
import json
from pathlib import Path
import subprocess

PINS = {
    "feat/v3.0": "0974ea183c692363ad7d475d374c765b6ee909d1",
    "yunqiagent-3.0": "b3971410f8b3cec30a247e5a5572c125673c0422",
    "RC4": "89fc018ef86750f744409400d9a83dd6f47d7946",
}
ROOT = Path(__file__).resolve().parents[1]
MANIFEST = Path(__file__).with_name("rc4_legacy_checksums.json")


def blobs(pin):
    cmd = ["git", "-C", str(ROOT)]
    names = subprocess.check_output(cmd + ["ls-tree", "--name-only", "-r", pin,
                                           "crates/yq-db/migrations"]).decode().splitlines()
    objects = "".join(f"{pin}:{name}\n" for name in names).encode()
    data = subprocess.check_output(cmd + ["cat-file", "--batch"], input=objects)
    for i, name in enumerate(names, 1):
        header, data = data.split(b"\n", 1)
        size = int(header.split()[2])
        raw, data = data[:size], data[size+1:]
        num, description = Path(name).stem.split("_", 1)
        if int(num) != i:
            raise RuntimeError("non-contiguous SQL")
        yield i, description.replace("_", " "), raw


def expected(pin):
    rows = {}
    for i, _, raw in blobs(pin):
        lf = raw.replace(b"\r\n", b"\n")
        rows[str(i)] = sorted({hashlib.sha384(b).hexdigest() for b in
                              (raw, lf, lf.replace(b"\n", b"\r\n"))})
    return {"commit": pin, "checksums": rows}


if __name__ == "__main__":
    MANIFEST.write_text(json.dumps({k: expected(v) for k, v in PINS.items()}, indent=2) + "\n",
                        encoding="utf8", newline="\n")
