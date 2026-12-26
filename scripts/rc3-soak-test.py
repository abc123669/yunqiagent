"""Small deterministic regressions for the probe, never counted as real elapsed time."""
import errno
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import Mock, patch

root = Path(__file__).resolve().parent
connect = runpy.run_path(str(root / "rc3-soak.py"))["connect"]
review = runpy.run_path(str(root / "rc3-soak-review.py"))["review"]


class ProbeTests(unittest.TestCase):
    def dial(self, outcomes):
        handles = [Mock() for _ in outcomes]
        for handle, error in zip(handles, outcomes):
            handle.connect.side_effect = error
        return handles

    def test_transient_enobufs_is_recorded_before_retry(self):
        sockets = self.dial([OSError(10055, "fixture"), OSError(errno.ENOBUFS, "fixture"), None])
        codes = []
        with patch.dict(connect.__globals__, HTTPConnection=Mock(side_effect=sockets)), patch("time.sleep") as wait:
            self.assertIs(connect(1234, codes.append), sockets[-1])
        self.assertEqual(codes, [10055, errno.ENOBUFS])
        self.assertEqual(wait.call_count, 2)
        for conn in sockets:
            conn.request.assert_not_called()
        for conn in sockets[:-1]:
            conn.close.assert_called_once()

    def test_retry_is_finite_and_hard_errors_fail(self):
        for code, limit in [(10055, 5), (errno.ECONNREFUSED, 1)]:
            sockets = self.dial([OSError(code, "fixture")] * limit)
            codes = []
            with patch.dict(connect.__globals__, HTTPConnection=Mock(side_effect=sockets)), patch("time.sleep"):
                with self.assertRaises(OSError):
                    connect(1234, codes.append)
            self.assertEqual(codes, [code] * limit)
            for conn in sockets:
                conn.close.assert_called_once()
                conn.request.assert_not_called()

    def test_dead_driver_never_counts_as_a_long_run(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            path = folder / "status.json"
            path.write_text('{"status":"observing","updated":"2000-01-01T00:00:00+00:00",'
                            '"interval":30,"duration":86400,"samples":0,"binary_sha256":"bad"}')
            data = review(folder, path)
            self.assertTrue(data["stale"])
            self.assertFalse(data["hash_matches"])
            self.assertFalse(data["completed_24h_without_gaps"])


if __name__ == "__main__":
    unittest.main()
