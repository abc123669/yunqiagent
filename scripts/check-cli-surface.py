"""Compare actual Clap help trees without invoking a provider, database, task or worker."""
import json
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
    old, full, personal = map(tree, sys.argv[1:4])
    print(json.dumps(dict(before=len(old), full=len(full), personal=len(personal),
                          new_on_full=sorted(full-old), removed_on_full=sorted(old-full)),
                     ensure_ascii=False))
    if old-full:
        raise SystemExit(1)
