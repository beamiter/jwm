#!/usr/bin/env python3
"""Exercise the receipt CLI using the real deterministic search corpus."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


HERE = Path(__file__).resolve().parent


class TrialSummary(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.root = Path(directory.name)
        corpus = cls.root / "corpus"
        subprocess.run([sys.executable, HERE / "make-search-benchmark-corpus.py", corpus],
                       check=True, capture_output=True)
        cls.manifest = corpus / "manifest.json"
        fixture = json.loads(cls.manifest.read_text(encoding="utf-8"))
        cls.decoy = fixture["content_only_decoy"]
        paths = list(fixture["target_paths"])
        cls.second = paths[1]
        cls.row = dict(trial="a", app="JWM Files", app_version="fixture", os="Linux",
                       machine="isolated", filesystem="test", display="X11",
                       locale="C.UTF-8", build="release", recording="manual",
                       surface="fresh", index_state="building", os_cache="unknown",
                       timeout_ms=40, evidence="synthetic", outcome="observed",
                       query=fixture["query"], scope=fixture["root"],
                       mode="recursive-filename-substring", result_paths=paths,
                       paths_distinguishable=True, expected_target=paths[0],
                       opened_path=paths[0],
                       opened_sha256=fixture["target_paths"][paths[0]]["sha256"],
                       first_correct_ms=10, both_correct_ms=20, verified_open_ms=30,
                       actions=3, index_prep_ms=50)

    def run_cli(self, rows):
        trials = self.root / "trials.jsonl"
        trials.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
        return subprocess.run([sys.executable, HERE / "summarize-search-trials.py",
                               self.manifest, trials], capture_output=True, text=True)

    def test_failures_never_enter_latency_statistics(self):
        rows = [self.row, dict(self.row, trial="b", opened_path=self.second),
                dict(self.row, trial="c", result_paths=[self.second, self.second]),
                dict(self.row, trial="d", outcome="timeout"),
                dict(self.row, trial="e", verified_open_ms=41),
                dict(self.row, trial="f", paths_distinguishable=False),
                dict(self.row, trial="g", mode="content"),
                dict(self.row, trial="h", scope="outside-root"),
                dict(self.row, trial="i", result_paths=self.row["result_paths"] + [self.decoy])]
        result = self.run_cli(rows)
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["recorded"], group["passed"]), (9, 1))
        self.assertEqual([r["reason"] for r in group["failures"]], [
            "wrong-or-unverified-open", "incorrect-result-set", "timeout",
            "invalid-timing", "ambiguous-duplicates", "wrong-search-mode",
            "scope-or-query-mismatch", "incorrect-result-set",
        ])
        self.assertEqual(group["verified_open_ms"]["count"], 1)
        self.assertEqual(group["index_prep_ms"]["p95_nearest_rank"], 50)

    def test_repeatable_cohorts_and_nearest_rank(self):
        rows = [dict(self.row, trial=str(i), verified_open_ms=20 + i / 2)
                for i in range(30)]
        rows.append(dict(self.row, trial="different", index_state="ready"))
        result = self.run_cli(rows)
        self.assertEqual(result.returncode, 0, result.stderr)
        first, second = json.loads(result.stdout)["cohorts"]
        self.assertEqual((first["passed"], second["passed"]), (30, 1))
        self.assertFalse(first["has_30_verified_observations"])
        self.assertEqual(first["verified_open_ms"]["p95_nearest_rank"], 34)

    def test_invalid_input(self):
        for rows in ([], [self.row, self.row], [dict(self.row, evidence="observed")]):
            with self.subTest(rows=len(rows)):
                result = self.run_cli(rows)
                self.assertEqual(result.returncode, 2)
                self.assertFalse(result.stdout)


if __name__ == "__main__":
    unittest.main()
