"""Compare actual Clap help trees without invoking a provider, database, task or worker."""
import json
from pathlib import Path
import re
import subprocess
import sys


def commands(exe, args):
    text = subprocess.check_output([exe, *args, "--help"], timeout=4, text=True)
    segment = text.partition("Commands:\n")[2].split("\n\n", 1)[0]
    return [name for name in re.findall(r"^  ([a-z0-9][a-z0-9-]*)(?:\s|$)", segment, re.M)
            if name != "help"]


def tree(exe):
    queue = [()]
    found = set()
    for args in queue:
        for name in commands(exe, args):
            sub = (*args, name)
            found.add(" ".join(sub))
            queue.append(sub)
    return found


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--check":
        for profile, name in [("service", "yunqiagent"), ("personal", "yunqiagent-local")]:
            expected = set(Path(__file__).with_name(profile + ".commands").read_text().splitlines())
            actual = tree(Path(sys.argv[2]) / name)
            if not expected or expected != actual:
                raise SystemExit(f"{name}: removed={sorted(expected-actual)}, added={sorted(actual-expected)}")
            print(f"{name}: {len(actual)} command paths")
        sys.exit(0)
    if len(sys.argv) != 4:
        raise SystemExit("expected --check BIN_DIR or OLD FULL PERSONAL")
    old, full, personal = map(tree, sys.argv[1:])
    if not all((old, full, personal)):
        raise SystemExit("empty command tree")
    print(json.dumps(dict(before=len(old), full=len(full), personal=len(personal),
                          new_on_full=sorted(full-old), removed_on_full=sorted(old-full)),
                     ensure_ascii=False))
    if old-full:
        raise SystemExit(1)
