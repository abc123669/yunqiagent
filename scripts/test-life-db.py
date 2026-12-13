#!/usr/bin/env python3
"""Run each LIFE database case in its own disposable local PostgreSQL database."""

import os
import re
import subprocess
import uuid
from urllib.parse import quote


def run_target(target: list[str], minimum: int) -> int:
    command = ["cargo", "test", "--locked", "-q", "-p", "yq-life", *target, "--", "--ignored"]
    listing = subprocess.check_output([*command, "--list"], text=True)
    tests = re.findall(r"^(\S+): test$", listing, re.MULTILINE)
    if len(tests) < minimum:
        raise SystemExit(f"{target}: expected at least {minimum} ignored database cases, found {tests}")
    for test in tests:
        name = f"yq_life_{uuid.uuid4().hex}"
        print(f"\nLIFE {test}", flush=True)
        subprocess.run(["createdb", name], check=True)
        try:
            # libpq and sqlx both read PGPASSWORD. Never put it in the command line.
            user = quote(os.environ["PGUSER"], safe="")
            url = f"postgres://{user}@127.0.0.1:{os.environ['PGPORT']}/{name}"
            result = subprocess.run(
                [*command, "--exact", test, "--nocapture"],
                env={**os.environ, "YQ_TEST_DATABASE_URL": url},
                text=True,
                stdout=subprocess.PIPE,
            )
            print(result.stdout, end="")
            result.check_returncode()
            if "test result: ok. 1 passed;" not in result.stdout:
                raise SystemExit(f"{test}: expected exactly one executed test")
        finally:
            # Never drop a caller-provided database, only the fresh name we just created.
            subprocess.run(["dropdb", name], check=True)
    return len(tests)


if __name__ == "__main__":
    if os.environ.get("PGHOST") != "127.0.0.1" or not os.environ.get("PGUSER"):
        raise SystemExit("Set PGHOST=127.0.0.1 and PGUSER for a disposable pgvector cluster")
    os.environ.setdefault("PGPORT", "5432")
    # Do not invoke the opt-in resident soak or external providers.
    count = run_target(["--lib"], 25) + run_target(["--test", "reminder_delivery"], 7)
    print(f"LIFE: {count} isolated PostgreSQL cases passed")
