"""Prevent crate-wide Clippy suppression and unchecked growth of oversized Rust modules."""
import re
import unittest
from pathlib import Path


class Structure(unittest.TestCase):
    def test_no_blanket_clippy_exemptions(self):
        offenders = []
        for path in Path("crates").rglob("*.rs"):
            source = path.read_text()
            if re.search(r"(?m)^\s*#!\[\s*(?:allow|expect)\([^]]*\b(?:clippy\s*::|warnings\b|unknown_lints\b)", source):
                offenders.append(str(path))
        self.assertEqual(offenders, [], "place a necessary lint exception on its specific item")

    def test_oversize_modules_do_not_grow(self):
        # These modules are already large. Freeze their actual post-refactor physical
        # size so routine fixes cannot recreate the old multi-purpose entry points.
        # Smaller files may grow up to the ordinary ceiling; large structural changes
        # require deliberate (reviewable) adjustment of the budget.
        budgets = {
            "crates/yq-core/src/tools/shell_guard.rs": 5350,
            "crates/yq-cli/src/main.rs": 4500,
            "crates/yq-cli/src/agent.rs": 3700,
            "crates/yq-hub/src/manager.rs": 4600,
            "crates/yq-master/src/lib.rs": 3200,
            "crates/yq-worker/src/runner.rs": 3300,
        }
        offenders = []
        for path in Path("crates").rglob("*.rs"):
            lines = len(path.read_text().splitlines())
            budget = budgets.get(path.as_posix(), 3000)
            if lines > budget:
                offenders.append((str(path), lines, budget))
        self.assertEqual(offenders, [])


if __name__ == "__main__":
    unittest.main()
