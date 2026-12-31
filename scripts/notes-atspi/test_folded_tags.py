"""Check cased/lower controls and reuse strict native driver model."""
from pathlib import Path
import copy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import probe
import folded_tags as folded
import saturated_tags as shared
import test_repeated_tags as existing


class FoldedTagsTests(unittest.TestCase):
    def test_fixture_admission_and_normalized_control(self):
        self.assertEqual(tuple(seed.lower() for seed in folded.CASE_SEEDS),
                         folded.LOWER_SEEDS)
        both = []
        for control in (False, True):
            with self.subTest(control=control), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                folded.write_fixture(probe, root, control)
                files = sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)
                self.assertEqual([p.name for p in files],
                                 [folded.identity(probe, i)[0] for i in range(128)])
                original = {p.name: p.read_bytes() for p in files}
                folded.verify_fixture(probe, original, control)
                both.append(original)
                self.assertEqual({q: len(folded.expected_indices(q)) for q in folded.COUNTS},
                                 folded.COUNTS)
                self.assertEqual(sum(b"<!-- jwm-tags: comment -->" in body for body in original.values()), 32)
                self.assertEqual(sum(b"`#hidden`" in body for body in original.values()), 32)
                self.assertTrue(all(len(body) >= 1024 for body in original.values()))
                bad = dict(original)
                bad["a.txt"] += b" #unexpected"
                with self.assertRaises(probe.ProbeError):
                    folded.verify_fixture(probe, bad, control)
                with self.assertRaises(probe.ProbeError):
                    folded.verify_fixture(probe, original, not control)
        for name in both[0]:
            self.assertEqual(both[0][name].decode().lower(), both[1][name].decode().lower())

    def test_receipt_and_actual_driver_contract(self):
        with patch.object(existing, "repeated", folded):
            helper = existing.RepeatedTagTests()
            helper.test_control_and_dense_receipts_cannot_substitute_for_one_another()
            for control in (False, True):
                helper.control_flow(control)
                receipts = helper.receipts(control)
                wrong = copy.deepcopy(receipts)
                wrong[0]["samples"][0]["tag:tag"]["matches"] = 63
                with self.assertRaises(ValueError):
                    shared.summarize(wrong, "a"*40, "b"*40, folded.fixture(control))

    def test_cli_excludes_wrong_fixture_and_requires_receipt(self):
        script = Path(probe.__file__)
        for flags in (
            ["--folded-tags"], ["--normalized-tags-control"],
            ["--folded-tags", "--repeated-tags"],
            ["--folded-tags", "--normalized-tags-control"],
            ["--normalized-tags-control", "--dense-code-control"],
        ):
            result = subprocess.run([sys.executable, str(script), *flags],
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 2)
            self.assertTrue("must be used together" in result.stderr
                            or "not allowed with argument" in result.stderr, result.stderr)


if __name__ == "__main__":
    unittest.main()
