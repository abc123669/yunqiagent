import ast
import hashlib
import shutil
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

from coverage_local import project_rows
from migration_history import check as check_migration_history, git
from mutation_local import MUTATIONS, verify_killed
from postgres import CaseFailed, connection, fixture_path, pg_tools, plan, run_case, run as run_cases


class Contracts(unittest.TestCase):
    def test_database_manifest_rejects_drift(self):
        case = "group pkg lib target tests::one"
        cases = {tuple(case.split()[1:]): "binary"}
        self.assertEqual(plan(cases, [case], "all"), [("binary", "tests::one")])
        for rows, suite in [([], "all"), ([case] * 2, "all"),
                            ([case + "_removed"], "all"), ([case], "typo")]:
            with self.subTest(rows=rows, suite=suite), self.assertRaises(ValueError):
                plan(cases, rows, suite)

    def test_postgres_case_requires_isolation_and_cleans_up_on_error(self):
        for env in ({}, {"PGHOST": "db.example", "PGUSER": "yq_test"},
                    {"PGHOST": "127.0.0.1", "PGUSER": "yq_test", "PGPORT": "999999"}):
            with self.assertRaises(ValueError):
                connection(env)
        self.assertEqual(connection({"PGHOST": "127.0.0.1", "PGUSER": "yq_test",
                                     "PGPORT": "5444", "PGPASSWORD": "p@ss?"}),
                         ("5444", "p@ss?"))

        name = "tests::fixture"
        sequence = [
            subprocess.CompletedProcess([], 0),
            subprocess.TimeoutExpired(["fixture-bin"], 180),
            subprocess.CompletedProcess([], 0),
        ]
        with patch("postgres.subprocess.run", side_effect=sequence) as sp:
            with self.assertRaises(subprocess.TimeoutExpired):
                run_case("/fixture-bin", name, "yq_case_abc_1", "5444", "p@ss?",
                         "/isolated-home", ("/createdb", "/dropdb"), "/fixture-tools")
        create, execute, drop = sp.call_args_list
        self.assertEqual(create.args[0][0], "/createdb")
        self.assertEqual(drop.args[0][0], "/dropdb")
        self.assertEqual(create.args[0][-1], drop.args[0][-1])
        self.assertEqual(drop.kwargs["check"], True)
        self.assertEqual(execute.kwargs["cwd"], "/isolated-home")
        self.assertEqual(execute.kwargs["env"]["PATH"], "/fixture-tools")
        self.assertEqual(execute.kwargs["env"]["YQ_TEST_DATABASE_URL"],
                         "postgres://yq_test:p%40ss%3F@127.0.0.1:5444/yq_case_abc_1")
        self.assertNotIn("PGPASSWORD", execute.kwargs["env"])
        self.assertNotIn("YQ_LLM_API_KEY", execute.kwargs["env"])

        for output in ("test result: ok. 0 passed; 0 failed; 0 ignored;",
                       "test result: ok. 1 passed; 0 failed; 1 ignored;"):
            with patch("postgres.subprocess.run", side_effect=[
                subprocess.CompletedProcess([], 0),
                subprocess.CompletedProcess([], 0, stdout=output),
                subprocess.CompletedProcess([], 0),
            ]) as sp, self.assertRaisesRegex(ValueError, "did not pass exactly once"):
                run_case("/fixture-bin", name, "yq_case_abc_1", "5444", "secret",
                         "/isolated-home", ("/createdb", "/dropdb"), "/fixture-tools")
            self.assertEqual(sp.call_args_list[-1].args[0][0], "/dropdb")

    def test_postgres_fixture_path_does_not_discover_host_agents(self):
        with tempfile.TemporaryDirectory() as directory:
            path = fixture_path(directory)
            self.assertIsNotNone(shutil.which("git", path=path))
            self.assertIsNotNone(shutil.which("sh", path=path))
            for program in ("codex", "claude", "opencode", "hermes", "dsh", "agy"):
                self.assertIsNone(shutil.which(program, path=path))

    def test_coverage_counts_project_code_not_dependencies(self):
        root = Path("/fixture-project")
        def entry(path, covered):
            return {"filename": str(path), "summary": {
                key: {"covered": covered, "count": 4}
                for key in ("lines", "functions", "regions")}}
        local = entry(root / "crates/yq-local/src/lib.rs", 2)
        other = entry(root / "crates/yq-hub/src/lib.rs", 4)
        dependency = entry(Path("/external/crates/dep/src/lib.rs"), 4)
        report = {"data": [{"files": [local, other, dependency]}]}
        self.assertEqual(project_rows(report, root, False)["totals"]["lines"]["percent"], 50)
        self.assertEqual(project_rows(report, root, True)["totals"]["lines"]["percent"], 75)
        with self.assertRaisesRegex(ValueError, "no exercised"):
            project_rows({"data": [{"files": [dependency]}]}, root, True)

    def test_mutation_evidence_requires_expected_assertion(self):
        case = MUTATIONS[0]
        expected = (f"test {case['test']} ... FAILED\n{case['failure']}\n"
                    "test result: FAILED. 0 passed; 1 failed; 0 ignored;")
        self.assertIsNone(verify_killed(101, expected, case))
        for code, output in [(0, expected), (101, "error: could not compile"),
                             (101, expected.replace(case["failure"], "other assertion"))]:
            with self.subTest(code=code, output=output), self.assertRaises(ValueError):
                verify_killed(code, output, case)

    def test_isolated_assertion_failure_does_not_hide_later_cases(self):
        import contextlib
        import io
        for error, expected in ((CaseFailed("fixture assertion"), 2),
                                (subprocess.CalledProcessError(1, "dropdb"), 1)):
            with patch("postgres.connection", return_value=("5444", "fixture")), \
                 patch("postgres.pg_tools", return_value=("createdb", "dropdb")), \
                 patch("postgres.prepare", return_value=[]), \
                 patch("postgres.inventory", return_value={}), \
                 patch("postgres.plan", return_value=[("fixture", "one"), ("fixture", "two")]), \
                 patch("postgres.fixture_path", return_value="/fixture"), \
                 patch("postgres.run_case", side_effect=[error, None]) as run, \
                 contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                    run_cases("all")
                self.assertEqual(run.call_count, expected)

    def test_pg_wrapper_preserves_each_invocation_name(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wrapper = root / "pg_wrapper"
            wrapper.write_text("#!/bin/sh\nexit 0\n")
            wrapper.chmod(0o755)
            for name in ("createdb", "dropdb"):
                (root / name).symlink_to(wrapper)
            self.assertEqual(pg_tools({"PG_BINDIR": tmp}),
                             [str(root / "createdb"), str(root / "dropdb")])

    def test_every_crate_is_checked(self):
        workspace = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]
        self.assertEqual(set(workspace["members"]),
                         {str(p.parent) for p in Path("crates").rglob("Cargo.toml")})
        self.assertEqual(workspace["default-members"], ["crates/yq-local"])

    def test_personal_dependency_boundary(self):
        tree = subprocess.check_output([
            "cargo", "tree", "--locked", "-p", "yq-local", "--edges", "normal,build",
            "--prefix", "none", "--format", "{p}"], text=True)
        names = {line.split()[0] for line in tree.splitlines()}
        self.assertIn("rusqlite", names)
        self.assertEqual({n for n in names if n.startswith("yq-")},
                         {"yq-local", "yq-llm", "yq-redact"})
        self.assertFalse({n for n in names if n.startswith(("sqlx", "wasmtime"))})

    def test_migrations_are_append_only(self):
        folder = Path("crates/yq-db/migrations")
        files = list(folder.glob("*.sql"))
        versions = [int(p.name.split("_")[0]) for p in files]
        self.assertEqual(len(set(versions)), len(files))
        self.assertTrue(all(v > 0 for v in versions))
        frozen = {}
        for line in Path("scripts/migrations.sha256").read_text().splitlines():
            digest, name = line.split(maxsplit=1)
            self.assertNotIn(Path(name), frozen)
            frozen[Path(name)] = digest
        self.assertEqual(set(frozen), set(files))
        for path, digest in frozen.items():
            self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), digest, str(path))

    def test_git_migration_history_rejects_rebaselined_changes(self):
        with tempfile.TemporaryDirectory(prefix="yunqi-migration-contract-") as directory:
            root = Path(directory)
            git("init", "-q", cwd=root)
            folder = root / "crates/yq-db/migrations"
            folder.mkdir(parents=True)
            published = folder / "0010_bootstrap.sql"
            published.write_bytes(b"SELECT 1;\n")
            ledger = root / "migrations.sha256"
            ledger.write_text(hashlib.sha256(published.read_bytes()).hexdigest())
            git("add", ".", cwd=root)
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "-qm", "known baseline", cwd=root)
            base = git("rev-parse", "HEAD", cwd=root).strip()
            self.assertEqual(check_migration_history(base, root), 1)
            (folder / "020_compatible.sql").write_bytes(b"SELECT 2;\n")
            self.assertEqual(check_migration_history(base, root), 1)

            backdated = folder / "009_backdated.sql"
            backdated.write_bytes(b"SELECT 3;\n")
            with self.assertRaisesRegex(ValueError, "below base"):
                check_migration_history(base, root)
            backdated.unlink()

            published.write_bytes(b"SELECT 999;\n")
            ledger.write_text(hashlib.sha256(published.read_bytes()).hexdigest())
            git("add", ".", cwd=root)
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "-qm", "altered history and matching checksum", cwd=root)
            with self.assertRaisesRegex(ValueError, "0010_bootstrap.sql"):
                check_migration_history(base, root)

            published.unlink()
            with self.assertRaisesRegex(ValueError, "0010_bootstrap.sql"):
                check_migration_history(base, root)

    def test_scripts_parse(self):
        for p in Path("scripts").glob("*.py"):
            ast.parse(p.read_text(), filename=str(p))
        for p in [*Path("scripts").glob("*.sh"), *Path("systemd").glob("*.sh"), Path("verify_phase1.sh")]:
            subprocess.run(["bash", "-n", str(p)], check=True)


if __name__ == "__main__":
    unittest.main()
