import ast
import hashlib
import subprocess
import tomllib
import unittest
from pathlib import Path

from postgres import plan


class Contracts(unittest.TestCase):
    def test_database_manifest_rejects_drift(self):
        case = "group pkg lib target tests::one"
        cases = {tuple(case.split()[1:]): "binary"}
        self.assertEqual(plan(cases, [case], "all"), [("binary", "tests::one")])
        for rows, suite in [([], "all"), ([case] * 2, "all"),
                            ([case + "_removed"], "all"), ([case], "typo")]:
            with self.subTest(rows=rows, suite=suite), self.assertRaises(ValueError):
                plan(cases, rows, suite)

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

    def test_scripts_parse(self):
        for p in Path("scripts").glob("*.py"):
            ast.parse(p.read_text(), filename=str(p))
        for p in [*Path("scripts").glob("*.sh"), *Path("systemd").glob("*.sh"), Path("verify_phase1.sh")]:
            subprocess.run(["bash", "-n", str(p)], check=True)


if __name__ == "__main__":
    unittest.main()
