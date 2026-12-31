#!/usr/bin/env python3
"""Collect versioned local or workspace Rust coverage using the active toolchain's LLVM tools."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile


def run(command, timeout, **kwargs):
    proc = subprocess.Popen(command, start_new_session=True, **kwargs)
    try:
        stdout, _ = proc.communicate(timeout=timeout)
    except BaseException:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
        raise
    if proc.returncode:
        raise subprocess.CalledProcessError(proc.returncode, command)
    return stdout


def project_rows(report, root, workspace):
    rows = {}
    keys = ("lines", "functions", "regions")
    for unit in report["data"]:
        for item in unit["files"]:
            try:
                path = Path(item["filename"]).resolve().relative_to(root).as_posix()
            except ValueError:
                continue
            if not path.startswith("crates/") or "/src/" not in path:
                continue
            if not workspace and path.split("/")[1] not in ("yq-local", "yq-llm", "yq-redact"):
                continue
            if path in rows:
                raise ValueError(f"duplicate coverage row: {path}")
            rows[path] = {key: {field: item["summary"][key][field]
                                for field in ("count", "covered")} for key in keys}
    if not rows or not any(row["lines"]["covered"] for row in rows.values()):
        raise ValueError("coverage report has no exercised project source lines")
    totals = {key: {field: sum(row[key][field] for row in rows.values())
                    for field in ("count", "covered")} for key in keys}
    for entry in totals.values():
        entry["percent"] = round(entry["covered"] * 100 / entry["count"], 2) if entry["count"] else None
    return {"source_files": rows, "totals": totals}


def enforce_local_lines(report, minimum):
    if not 0 < minimum <= 100:
        raise ValueError("minimum coverage must be in (0, 100]")
    rows = [entry["lines"] for path, entry in report["source_files"].items()
            if path.startswith("crates/yq-local/src/")]
    if not rows or not (count := sum(row["count"] for row in rows)):
        raise ValueError("local crate coverage is missing")
    covered = sum(row["covered"] for row in rows)
    if covered * 100 < minimum * count:
        raise ValueError(f"local line coverage {covered}/{count} below {minimum}%")
    return covered, count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace", action="store_true",
                        help="opt-in isolated whole-workspace native test graph")
    parser.add_argument("--jobs", type=int, choices=range(1, 4), default=3)
    parser.add_argument("--timeout", type=int, default=900, help="seconds per build/test command")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--min-local-line-percent", type=float, help="require a measured local-crate line-coverage floor")
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("timeout must be positive")
    if args.workspace and os.environ.get("GITHUB_ACTIONS") != "true":
        parser.error("workspace coverage is intended for an isolated GitHub Actions runner")
    root = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    dirty = bool(subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=no"],
                                         cwd=root, text=True).strip())
    if dirty:
        raise ValueError("commit tracked changes before collecting versioned coverage")
    rust = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line.split(": ", 1)[1] for line in rust.splitlines() if line.startswith("host: "))
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    llvm = sysroot / "lib" / "rustlib" / host / "bin"
    for name in ("llvm-profdata", "llvm-cov"):
        if not (llvm / name).is_file():
            parser.error("install the active Rust toolchain's llvm-tools-preview component")
    selection = ["--workspace"] if args.workspace else ["-p", "yq-local"]
    cargo = ["cargo", "test", "--locked", *selection, "--tests", "--jobs", str(args.jobs)]
    if args.offline:
        cargo.append("--offline")

    with tempfile.TemporaryDirectory(prefix="yq-coverage-") as scratch:
        tmp = Path(scratch)
        profiles = tmp / "profiles"
        profiles.mkdir()
        env = {**os.environ, "CARGO_TARGET_DIR": str(tmp / "target"),
               "RUSTFLAGS": "-C instrument-coverage"}
        env.pop("CARGO_ENCODED_RUSTFLAGS", None)
        env.pop("LLVM_PROFILE_FILE", None)
        output = run([*cargo, "--no-run", "--message-format=json-render-diagnostics"],
                     args.timeout, cwd=root, env=env, stdout=subprocess.PIPE, text=True)
        objects = set()
        for line in output.splitlines():
            row = json.loads(line)
            if row.get("reason") == "compiler-artifact" and row.get("executable"):
                if row["profile"]["test"] or row["target"]["kind"] == ["bin"]:
                    objects.add(row["executable"])
        if not objects:
            raise ValueError("no instrumented executable artifacts")
        env["LLVM_PROFILE_FILE"] = str(profiles / "%m-%p.profraw")
        run([*cargo, "--", "--test-threads=1"], args.timeout, cwd=root, env=env)
        raw = sorted(profiles.glob("*.profraw"))
        if not raw:
            raise ValueError("tests produced no coverage profiles")
        merged = tmp / "merged.profdata"
        run([str(llvm / "llvm-profdata"), "merge", "-sparse", *map(str, raw), "-o", str(merged)], 120)
        command = [str(llvm / "llvm-cov"), "export", "-summary-only",
                   f"-instr-profile={merged}"]
        first, *rest = sorted(objects)
        command.append(first)
        for binary in rest:
            command.extend(["-object", binary])
        exported = run(command, 120, stdout=subprocess.PIPE, text=True)
        report = project_rows(json.loads(exported), root, args.workspace)
    report.update(commit=revision, scope="workspace-native-tests" if args.workspace else "personal-native-tests",
                  rustc=rust, profile_count=len(raw))
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps(report["totals"], ensure_ascii=False))
    if args.min_local_line_percent is not None:
        covered, count = enforce_local_lines(report, args.min_local_line_percent)
        print(f"local line coverage: {covered}/{count} ({100*covered/count:.2f}%)")


if __name__ == "__main__":
    main()
