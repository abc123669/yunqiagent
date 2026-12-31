#!/usr/bin/env python3
"""Check benchmark evidence against synthetic Cargo events, with no Cargo build."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

script = Path(__file__).with_name("measure-build.py")
spec = importlib.util.spec_from_file_location("measure_build", script)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class BuildEvidence(unittest.TestCase):
    def test_exact_cargo_artifact_and_success_required(self):
        with tempfile.TemporaryDirectory() as d:
            target = Path(d).resolve()
            executable = target / "native" / "debug" / "yunqiagent-local"
            executable.parent.mkdir(parents=True)
            executable.write_bytes(b"binary")
            artifact = {"reason": "compiler-artifact",
                        "target": {"name": "yunqiagent-local", "kind": ["bin"]},
                        "executable": str(executable)}
            success = {"reason": "build-finished", "success": True}
            failure = {"reason": "build-finished", "success": False}

            def read(*events):
                return m.find_artifact(map(json.dumps, events), "yunqiagent-local", target)

            self.assertEqual(read(artifact, success), executable)
            # A leftover warm binary is not proof that this build succeeded.
            self.assertIsNone(read(success))
            self.assertIsNone(read(artifact, failure))
            self.assertIsNone(read(artifact))
            self.assertIsNone(read({**artifact, "executable": str(target / "missing")}, success))
            self.assertIsNone(read({**artifact, "target": {"name": "yunqiagent-local", "kind": ["lib"]}}, success))
            self.assertEqual(m.sha256(executable),
                             "9a3a45d01531a20e89ac6ae10b0b0beb0492acd7216a368aa062d1a5fecaf9cd")

    def test_artifact_outside_target_refused(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            target = root / "target"
            target.mkdir()
            outside = root / "outside"
            outside.touch()
            events = [
                {"reason": "compiler-artifact", "target": {"name": "cli", "kind": ["bin"]},
                 "executable": str(outside)},
                {"reason": "build-finished", "success": True},
            ]
            self.assertIsNone(m.find_artifact(map(json.dumps, events), "cli", target))


if __name__ == "__main__":
    unittest.main()
