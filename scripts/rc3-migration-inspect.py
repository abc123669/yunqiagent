"""Read-only preflight. No chat, identity, URL or secret is printed.

Usage: set DATABASE_URL in a private environment, then run this script from
the source package. Exit 0 means an exact Homecoming ledger prefix or empty
schema. Exit 2 means stop. Nothing is changed in either case.
"""

from hashlib import sha384
from pathlib import Path
import json
import os
import sys

import psycopg


def signatures(body, old=False):
    options = {body}
    if old:
        lf = body.replace(b"\r\n", b"\n")
        options.update((lf, lf.replace(b"\n", b"\r\n")))
    return {sha384(b).digest() for b in options}


def inspect(db):
    if db.execute("SHOW transaction_read_only").fetchone()[0] != "on":
        raise RuntimeError("read only required")
    row = db.execute(
        "SELECT to_regclass('_sqlx_migrations') IS NOT NULL, "
        "EXISTS (SELECT FROM pg_tables WHERE schemaname=current_schema())"
    ).fetchone()
    if not row[0]:
        return {"lineage": "untracked" if row[1] else "empty", "compatible": not row[1]}
    ledger = db.execute(
        "SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version"
    ).fetchall()
    report = {"version": ledger[-1][0] if ledger else 0, "compatible": False}
    if (
        not ledger
        and db.execute(
            "SELECT EXISTS (SELECT FROM pg_tables WHERE schemaname=current_schema() AND tablename<>'_sqlx_migrations')"
        ).fetchone()[0]
    ):
        return dict(report, lineage="untracked")
    files = sorted(
        (Path(__file__).resolve().parents[1] / "crates" / "yq-db" / "migrations").glob("*.sql")
    )
    if len(files) < 44 or any(int(f.name.split("_")[0]) != n for n, f in enumerate(files, 1)):
        raise RuntimeError("source catalog unavailable")
    catalog = [signatures(f.read_bytes(), i <= 30) for i, f in enumerate(files, 1)]
    lineage = "Homecoming/common"
    if len(ledger) >= 35:
        if ledger[34][2] in catalog[39]:
            lineage = "Homecoming/RC2"
            catalog[34:41] = catalog[39:41] + catalog[34:39]
        else:
            lineage = "Homecoming/context"
    for i, (v, ok, checksum) in enumerate(ledger, 1):
        if v != i or not ok or i > len(catalog):
            return dict(report, lineage="gap, failed or newer migration", check_version=i)
        if checksum not in catalog[i - 1]:
            # Recognize a branch by its first divergent file only. Recognition
            # is informational; neither result ever authorizes an upgrade.
            legacy = {
                (28, "feat/v3.0"): (
                    "6f279a157a338dc66c4dfe74f1d8a7a77498c7cffaeac83ccb2befdab2e5e830eb1e0cd3c2d7fb2e3d784f13e130bc94",
                    "f1de94fa785d86fe66a8217d9b42a51ade778f69708bb3e5667016062ec3bd507e958526ab35614493d2ce5da712194e",
                ),
                (29, "yunqiagent-3.0"): (
                    "490f219d96ce4db0128d9e34a487b0bfe550316a0127b057dea6072fa78e9245e5a4de3603f577cc4524924dad52915a",
                    "942cf42c4629622b81bfc986a8dabba9e7eeb789ff42cc0bda6a9ce49b89103c040c636c491512cb2b8bf23b7b977cc7",
                ),
            }
            hint = next(
                (name for (at, name), keys in legacy.items() if i == at and checksum.hex() in keys),
                "unknown",
            )
            return dict(report, lineage=hint, check_version=i, action="archive and review offline")
    return dict(report, lineage=lineage, compatible=True)


if __name__ == "__main__":
    try:
        with psycopg.connect(
            os.environ["DATABASE_URL"],
            connect_timeout=8,
            options="-c default_transaction_read_only=on -c statement_timeout=10000",
        ) as db:
            report = inspect(db)
    except Exception as exc:
        print(json.dumps({"compatible": False, "error": type(exc).__name__}))
        sys.exit(2)
    print(json.dumps(report))
    sys.exit(0 if report["compatible"] else 2)
