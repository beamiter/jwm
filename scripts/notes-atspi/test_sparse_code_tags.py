"""Check the sparse-code/dense-code workload and reuse the strict driver oracle."""
from pathlib import Path
import copy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import probe
import sparse_code_tags as code
import saturated_tags as shared
import test_repeated_tags as existing


class SparseCodeTests(unittest.TestCase):
    def test_fixture_admission_and_order(self):
        for control in (False, True):
            with self.subTest(control=control), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                code.write_fixture(probe, root, control)
                files = sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)
                self.assertEqual([p.name for p in files],
                                 [code.identity(probe, i)[0] for i in range(128)])
                original = {p.name: p.read_bytes() for p in files}
                code.verify_fixture(probe, original, control)
                self.assertEqual({q: len(code.expected_indices(q)) for q in code.COUNTS},
                                 code.COUNTS)
                self.assertEqual(sum(b"<!-- jwm-tags: comment -->" in body for body in original.values()), 32)
                self.assertTrue(all(len(body) >= 1024 for body in original.values()))
                self.assertEqual(sum(code.DENSE.encode("utf8") in body for body in original.values()),
                                 128 if control else 32)
                self.assertEqual(sum(code.ORDINARY.encode("utf8") in body for body in original.values()),
                                 0 if control else 96)
                bad = dict(original)
                bad["a.txt"] += b" #unexpected"
                with self.assertRaises(probe.ProbeError):
                    code.verify_fixture(probe, bad, control)
                with self.assertRaises(probe.ProbeError):
                    code.verify_fixture(probe, original, not control)

    def test_receipt_and_actual_driver_contract(self):
        # Same strict ordered rows/editor bytes/identity-negative transport
        # oracle as the previously accepted repeated-tag fixture. Only the
        # synthetic workload and its identities differ.
        with patch.object(existing, "repeated", code):
            helper = existing.RepeatedTagTests()
            helper.test_control_and_dense_receipts_cannot_substitute_for_one_another()
            for control in (False, True):
                helper.control_flow(control)
                receipts = helper.receipts(control)
                wrong = copy.deepcopy(receipts)
                wrong[0]["samples"][0]["tag:tag"]["matches"] = 63
                with self.assertRaises(ValueError):
                    shared.summarize(wrong, "a"*40, "b"*40, code.fixture(control))

    def test_cli_excludes_wrong_fixture_and_requires_receipt(self):
        script = Path(probe.__file__)
        for flags in (
            ["--sparse-code-tags"],
            ["--dense-code-control"],
            ["--sparse-code-tags", "--repeated-tags"],
            ["--dense-code-control", "--sparse-code-tags"],
        ):
            result = subprocess.run([sys.executable, str(script), *flags],
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 2)
            self.assertTrue("must be used together" in result.stderr
                            or "not allowed with argument" in result.stderr, result.stderr)


if __name__ == "__main__":
    unittest.main()
