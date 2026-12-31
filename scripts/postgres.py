#!/usr/bin/env python3
"""Compile the locked workspace test graph once; dispatch named binaries locally without rebuilding."""
import argparse
import json
import os
import re
import secrets
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib.parse import quote


def prepare():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]))
    names = {p["id"]: p["name"] for p in metadata["packages"]}
    pro = subprocess.Popen(["cargo", "test", "--workspace", "--locked", "--no-run",
                            "--message-format=json-render-diagnostics"],
                           stdout=subprocess.PIPE, text=True)
    rows = []
    for line in pro.stdout:
        item = json.loads(line)
        if item.get("reason") != "compiler-artifact" or not item.get("executable"):
            continue
        if not item["profile"]["test"] or item["package_id"] not in names:
            continue
        t = item["target"]
        rows.append([names[item["package_id"]], t["kind"][0], t["name"], item["executable"]])
    if pro.wait() != 0:
        raise SystemExit(pro.returncode)
    if not rows:
        raise SystemExit("no test artifacts produced")
    return rows


EXTERNAL = {
    ("yq-hub", "lib", "yq_hub", "adapters::opencode::tests::live_health_round_trip"),
    ("yq-hub", "lib", "yq_hub", "adapters::dsh::windows_tests::windows_desktop_launcher_runs_real_headless_task_from_environment"),
}


def inventory(rows):
    cases = {}
    for pkg, kind, target, binary in rows:
        listing = subprocess.check_output([binary, "--ignored", "--list"], text=True, timeout=30)
        for line in listing.splitlines():
            if line.endswith(": test"):
                key = (pkg, kind, target, line.removesuffix(": test"))
                if key in cases:
                    raise ValueError(f"duplicate test: {key}")
                if key not in EXTERNAL:
                    cases[key] = binary
    return cases


def plan(cases, lines, suite):
    expected = {}
    for line in lines:
        label, pkg, kind, target, name = line.split()
        key = (pkg, kind, target, name)
        if key in expected:
            raise ValueError(f"duplicate case: {key}")
        expected[key] = label
    if cases.keys() != expected.keys():
        raise ValueError(f"unassigned: {cases.keys()-expected.keys()}, missing: {expected.keys()-cases.keys()}")
    selected = [(cases[key], key[-1]) for key, label in expected.items()
                if suite in ("all", label)
                or (suite == "legacy" and label.startswith("legacy_"))
                or (suite == "extended" and label.startswith("extra_"))]
    if not selected:
        raise ValueError(f"empty suite: {suite}")
    return selected


def connection(environ):
    if environ.get("PGHOST") != "127.0.0.1" or environ.get("PGUSER") != "yq_test":
        raise ValueError("requires disposable local PostgreSQL as yq_test")
    port = environ.get("PGPORT", "")
    if not port.isascii() or not port.isdecimal() or len(port) > 5 or not 1 <= int(port) <= 65535:
        raise ValueError("set PGPORT to the disposable PostgreSQL port")
    password = environ.get("PGPASSWORD")
    if not password:
        raise ValueError("set PGPASSWORD for the disposable yq_test role")
    return port, password


def pg_tools(environ):
    bindir = environ.get("PG_BINDIR")
    paths = [Path(bindir, name) if bindir else shutil.which(name)
             for name in ("createdb", "dropdb")]
    if any(not path or not Path(path).is_file() or not os.access(path, os.X_OK) for path in paths):
        raise ValueError("requires createdb and dropdb (set PG_BINDIR if not on PATH)")
    return [str(Path(path).absolute()) for path in paths]


# The hub CLI regressions discover executors on PATH. Expose only system tools
# used by our fixtures, never an installed coding agent from the caller's host.
FIXTURE_PROGRAMS = ("git", "sh", "bash", "env", "sleep", "cat", "true", "false",
                    "touch", "mkdir", "rm", "chmod", "cp", "mv", "printf", "pwd")


def fixture_path(scratch):
    directory = Path(scratch) / "bin"
    directory.mkdir()
    for name in FIXTURE_PROGRAMS:
        program = shutil.which(name, path="/usr/bin:/bin")
        if not program:
            raise ValueError(f"missing system fixture executable: {name}")
        (directory / name).symlink_to(Path(program).resolve())
    return str(directory)


class CaseFailed(ValueError):
    """A test failed; its isolated database was successfully removed."""


def run_case(binary, name, db, port, password, scratch, tools, path):
    createdb, dropdb = tools
    common = ["--host=127.0.0.1", f"--port={port}", "--username=yq_test",
              "--maintenance-db=postgres", "--no-password"]
    fixture_env = {
        "PATH": path,
        "GIT_CONFIG_NOSYSTEM": "1",
        "HOME": scratch,
        "USERPROFILE": scratch,
        "XDG_CONFIG_HOME": str(Path(scratch) / "config"),
        "XDG_DATA_HOME": str(Path(scratch) / "data"),
        "TMPDIR": scratch,
    }
    pg_env = dict(fixture_env, PATH="/usr/bin:/bin", PGPASSWORD=password)
    subprocess.run([createdb, *common, "--template=template0", db],
                   env=pg_env, check=True, timeout=30)
    try:
        url = f"postgres://yq_test:{quote(password, safe='')}@127.0.0.1:{port}/{db}"
        result = subprocess.run(
            [binary, "--ignored", "--exact", name, "--test-threads=1"],
            env=dict(fixture_env, YQ_TEST_DATABASE_URL=url, YQ_SOAK_SECONDS="12"),
            cwd=scratch, text=True, stdout=subprocess.PIPE, timeout=180)
        if result.returncode or not re.search(
                r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M):
            raise CaseFailed(f"{name} did not pass exactly once\n{result.stdout}")
    finally:
        subprocess.run([dropdb, *common, "--force", db],
                       env=pg_env, check=True, timeout=30)


def run(suite):
    port, password = connection(os.environ)
    tools = pg_tools(os.environ)
    lines = Path(__file__).with_suffix(".cases").read_text().splitlines()
    tests = plan(inventory(prepare()), lines, suite)
    prefix = f"yq_case_{secrets.token_hex(8)}"
    failed = []
    for i, (binary, name) in enumerate(tests, 1):
        print(f"[{i}/{len(tests)}] {name}", flush=True)
        with tempfile.TemporaryDirectory(prefix=f"{prefix}_{i}_") as scratch:
            try:
                run_case(binary, name, f"{prefix}_{i}", port, password, scratch, tools, fixture_path(scratch))
            except CaseFailed as error:
                # Independent test failures need not hide later cases. Setup or
                # cleanup errors still abort: do not continue on an unsafe host.
                print(error, file=sys.stderr, flush=True)
                failed.append(name)
    if failed:
        raise ValueError(f"{len(failed)}/{len(tests)} cases failed: {', '.join(failed)}")
    print(f"{len(tests)} isolated PostgreSQL cases passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", help="all, legacy, extended, or a label from postgres.cases")
    try:
        run(parser.parse_args().suite)
    except (ValueError, subprocess.SubprocessError) as exc:
        parser.exit(1, f"PostgreSQL acceptance failed: {exc}\n")
