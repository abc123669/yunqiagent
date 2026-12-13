#!/usr/bin/env python3
"""Check tracked source files; never import, execute or rewrite project code."""

import ast
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path


MIGRATIONS = "crates/yq-db/migrations/"
TEXT_SUFFIXES = {
    ".example", ".lock", ".md", ".ps1", ".py", ".rs", ".service",
    ".sh", ".sql", ".toml", ".yaml", ".yml",
}
TEXT_NAMES = {"LICENSE-APACHE", "LICENSE-MIT", ".gitattributes", ".gitignore"}
PATCH_LINE = re.compile(
    r"^(?:[<=>|]{7}(?: |$)|\*\*\* (?:Begin|End|Update File|Add File|Delete File)\b"
    r"|@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@|diff --git |[+-]{3} [ab]/)"
)
# These already-applied SQL files contain a final CRLF. Normalizing them breaks SQLx checksums.
HISTORICAL_MIXED = {
    "014_memory_revision.sql", "016_memory_embeddings.sql",
    "018_cognitive_request_budget.sql", "019_memory_proposal_resolution.sql",
    "020_cognitive_provider_capabilities.sql", "021_goal_proposals.sql",
}


def git(*args: str) -> list[str]:
    output = subprocess.check_output(["git", *args]).decode("utf-8")
    return [s for s in output.split("\0") if s]


def inspect(path: str, data: bytes) -> list[str]:
    p = Path(path)
    errors = []

    def problem(line: int, detail: str) -> None:
        errors.append(f"{path}:{line}: {detail}")

    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        return [f"{path}: invalid UTF-8 at byte {exc.start}"]
    if text.startswith("\ufeff"):
        problem(1, "unexpected BOM")
    clean = text.replace("\r\n", "")
    if "\r" in clean:
        problem(1, "bare CR")
    if "\n" in clean and "\r\n" in text:
        if not (path.startswith(MIGRATIONS) and p.name in HISTORICAL_MIXED):
            problem(1, "mixed CRLF and LF")
    if text and not text.endswith("\n"):
        problem(1, "missing final newline")

    for line, row in enumerate(text.splitlines(), 1):
        if row.rstrip() != row:
            problem(line, "trailing whitespace")
        if PATCH_LINE.match(row):
            problem(line, "merge conflict or unapplied patch marker")
        if p.suffix == ".rs" and re.match(r"^\s*#!\s*\[\s*allow\s*\(", row):
            problem(line, "scope lint exceptions to the specific item and explain why")

    try:
        if p.suffix == ".py":
            ast.parse(text, filename=path)
        elif p.suffix == ".toml" or p.name == "Cargo.lock":
            tomllib.loads(text)
    except (SyntaxError, tomllib.TOMLDecodeError) as exc:
        problem(getattr(exc, "lineno", 1), str(exc))
    return errors


def main() -> int:
    base = os.environ.get("YQ_BASE_COMMIT", "")
    errors = []
    if base and base.strip("0"):
        if not re.fullmatch("[a-fA-F0-9]{40,64}", base):
            sys.exit("YQ_BASE_COMMIT must be a full Git object ID")
        changed = git(
            "diff", "-z", "--name-only", "--no-renames", "--diff-filter=MDT",
            base, "HEAD", "--", MIGRATIONS,
        )
        errors.extend(f"{path}: applied migration changed; add a new migration" for path in changed)

    files = git("ls-files", "-z")
    checked = lines = 0
    versions = {}
    for path in files:
        p = Path(path)
        if p.suffix not in TEXT_SUFFIXES and p.name not in TEXT_NAMES:
            continue
        if p.is_symlink() or not p.is_file():
            errors.append(f"{path}: expected tracked regular file")
            continue
        if path.startswith(MIGRATIONS) and p.suffix == ".sql":
            version, _, _ = p.name.partition("_")
            if not version.isdigit() or int(version) in versions:
                errors.append(f"{path}: invalid or duplicate migration number")
            else:
                versions[int(version)] = path
        data = p.read_bytes()
        checked += 1
        lines += data.count(b"\n")
        errors.extend(inspect(path, data))
    print(f"source: {checked}/{len(files)} tracked files, {lines} lines, {len(versions)} migrations")
    if errors:
        print("\n".join(errors), file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
