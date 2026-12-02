#!/usr/bin/env python3
"""Exercise the receipt CLI using the real deterministic search corpus."""

import hashlib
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
        cls.targets = fixture["target_paths"]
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

    def run_cli(self, rows, *options):
        trials = self.root / "trials.jsonl"
        trials.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
        return subprocess.run([sys.executable, HERE / "summarize-search-trials.py",
                               self.manifest, trials, *options], capture_output=True, text=True)

    def bound_rows(self, count=30):
        """Synthetic regression inputs, never claimed as measured performance."""
        rows = []
        for i in range(count):
            target = self.row["result_paths"][i % 2]
            receipt = self.root / f"regression-trace-{i}.json"
            receipt.write_text(json.dumps({"fixture": "synthetic validator regression", "trial": str(i)}),
                               encoding="utf-8")
            rows.append(dict(self.row, trial=str(i), evidence="observed",
                             expected_target=target, opened_path=target,
                             opened_sha256=self.targets[target]["sha256"],
                             corpus_file_count=10_000,
                             manifest_sha256=hashlib.sha256(self.manifest.read_bytes()).hexdigest(),
                             timing_method="synthetic-regression-only", run_id="regression-1",
                             open_flow="native-reveal-then-open", post_validation_timeout_ms=60_000,
                             receipt=receipt.name, receipt_sha256=hashlib.sha256(receipt.read_bytes()).hexdigest()))
        return rows

    def strict_cli(self, rows):
        return self.run_cli(rows, "--evidence-root", str(self.root), "--require-comparative")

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

    def test_error_rate_keeps_timeouts_and_excludes_unavailable_states(self):
        rows = [self.row, dict(self.row, trial="bad", outcome="failed", reason="viewer crashed"),
                dict(self.row, trial="slow", outcome="timeout"),
                dict(self.row, trial="mode", outcome="unsupported", reason="no scoped name mode"),
                dict(self.row, trial="missing", outcome="not_run", reason="binary unavailable")]
        result = self.run_cli(rows)
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["recorded"], group["attempted"], group["passed"], group["failed_attempts"]),
                         (5, 3, 1, 2))
        self.assertAlmostEqual(group["error_rate"], 2 / 3)
        self.assertEqual((group["timeouts"], group["unsupported"], group["not_run"]), (1, 1, 1))
        self.assertEqual(group["verified_open_ms"]["count"], 1)
        self.assertEqual(group["index_prep_ms_all_attempts"]["count"], 3)

    def test_unavailable_only_has_no_latency_or_zero_error_claim(self):
        result = self.run_cli([dict(self.row, outcome="not_run", reason="missing isolated display")])
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual(group["attempted"], 0)
        self.assertIsNone(group["error_rate"])
        self.assertIsNone(group["verified_open_ms"])
        self.assertFalse(group["comparative_ready"])

    def test_unavailable_states_require_a_reason(self):
        for outcome in ("not_run", "unsupported", "failed"):
            with self.subTest(outcome=outcome):
                result = self.run_cli([dict(self.row, outcome=outcome)])
                self.assertEqual(result.returncode, 1, result.stderr)
                group, = json.loads(result.stdout)["cohorts"]
                self.assertEqual(group["failures"][0]["reason"], "missing-outcome-reason")

    def test_strict_accepts_bound_balanced_sample_with_intact_receipts(self):
        result = self.strict_cli(self.bound_rows())
        self.assertEqual(result.returncode, 0, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertTrue(group["comparative_ready"])
        self.assertTrue(group["receipt_integrity_checked"])
        self.assertEqual(sorted(group["successful_targets"].values()), [15, 15])
        self.assertEqual(group["error_rate"], 0)

    def test_strict_rejects_short_unbalanced_and_synthetic_samples(self):
        cases = [self.bound_rows(29),
                 [dict(row, expected_target=self.row["expected_target"],
                       opened_path=self.row["opened_path"], opened_sha256=self.row["opened_sha256"])
                  for row in self.bound_rows()],
                 [dict(row, evidence="synthetic") for row in self.bound_rows()]]
        for rows in cases:
            with self.subTest(count=len(rows), evidence=rows[0]["evidence"]):
                result = self.strict_cli(rows)
                self.assertEqual(result.returncode, 1, result.stderr)
                group, = json.loads(result.stdout)["cohorts"]
                self.assertFalse(group["comparative_ready"])
                # The original CLI still allows a successful pilot summary.
                self.assertEqual(self.run_cli(rows).returncode, 0)

    def test_thirty_successes_never_hide_an_additional_failed_attempt(self):
        rows = self.bound_rows(31)
        rows[-1]["outcome"] = "timeout"
        result = self.strict_cli(rows)
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertTrue(group["has_30_verified_observations"])
        self.assertTrue(group["comparative_ready"])
        self.assertFalse(group["all_trials_passed"])
        self.assertEqual((group["passed"], group["attempted"], group["timeouts"]), (30, 31, 1))
        self.assertAlmostEqual(group["error_rate"], 1 / 31)
        self.assertTrue(group["attempt_count_complete"])
        self.assertEqual(group["total_attempted"], 31)
        self.assertEqual(group["driver_interruptions"], 0)

    def test_driver_interruption_does_not_invent_a_query_after_thirty_successes(self):
        rows = self.bound_rows(31)
        interrupted = rows[-1]
        interrupted.update(outcome="driver_interrupted", query_started="unknown",
                           reason="driver exited during an unclassified query or cleanup")
        for key in ("first_correct_ms", "both_correct_ms", "verified_open_ms", "actions"):
            interrupted.pop(key)
        result = self.strict_cli(rows)
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["recorded"], group["attempted"], group["passed"], group["failed_attempts"]),
                         (31, 30, 30, 0))
        self.assertEqual(group["driver_interruptions"], 1)
        self.assertFalse(group["attempt_count_complete"])
        self.assertIsNone(group["total_attempted"])
        self.assertIsNone(group["error_rate"])
        self.assertEqual(group["known_attempt_error_rate"], 0)
        self.assertTrue(group["has_30_verified_observations"])
        self.assertEqual(sorted(group["successful_targets"].values()), [15, 15])
        self.assertEqual(group["verified_open_ms"]["count"], 30)
        self.assertFalse(group["comparative_ready"])
        self.assertFalse(group["all_trials_passed"])
        self.assertIn("driver-interruption-unclassified-query", group["comparative_issues"])

    def test_first_driver_interruption_does_not_claim_zero_attempts_or_zero_error(self):
        row, = self.bound_rows(1)
        row.update(outcome="driver_interrupted", query_started="unknown",
                   reason="first trial record was truncated")
        for key in ("first_correct_ms", "both_correct_ms", "verified_open_ms", "actions"):
            row.pop(key)
        result = self.strict_cli([row])
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["attempted"], group["failed_attempts"], group["driver_interruptions"]), (0, 0, 1))
        self.assertIsNone(group["total_attempted"])
        self.assertIsNone(group["error_rate"])
        self.assertIsNone(group["known_attempt_error_rate"])
        self.assertFalse(group["comparative_ready"])
        self.assertIsNone(group["verified_open_ms"])

    def test_driver_interruption_requires_explicit_uncertainty_without_task_metrics(self):
        row, = self.bound_rows(1)
        row.update(outcome="driver_interrupted", query_started="unknown", reason="driver killed")
        for key in ("first_correct_ms", "both_correct_ms", "verified_open_ms", "actions"):
            row.pop(key)
        for change in ({"query_started": True}, {"query_started": False}, {"query_started": None},
                       {"reason": ""}, {"verified_open_ms": 10}, {"actions": 0}):
            with self.subTest(change=change):
                result = self.strict_cli([dict(row, **change)])
                self.assertEqual(result.returncode, 2)
                self.assertIn("driver_interrupted", result.stderr)

    def test_state_run_and_timing_cohorts_cannot_pool_samples(self):
        for key, value in (("surface", "reused"), ("run_id", "regression-2"),
                           ("timing_method", "different-clock"), ("open_flow", "clipboard-path-fallback"),
                           ("post_validation_timeout_ms", 30_000)):
            rows = self.bound_rows()
            for row in rows[15:]:
                row[key] = value
            result = self.strict_cli(rows)
            self.assertEqual(result.returncode, 1, result.stderr)
            cohorts = json.loads(result.stdout)["cohorts"]
            self.assertEqual([group["passed"] for group in cohorts], [15, 15])
            self.assertTrue(all(not group["comparative_ready"] for group in cohorts))

    def test_cross_corpus_rows_are_invalid_even_with_identical_target_proofs(self):
        row, = self.bound_rows(1)
        for change in ({"corpus_file_count": 100_000}, {"manifest_sha256": "0" * 64}):
            result = self.run_cli([dict(row, **change)])
            self.assertEqual(result.returncode, 2)
            self.assertFalse(result.stdout)

    def test_receipt_tampering_and_missing_files_are_invalid(self):
        row, = self.bound_rows(1)
        for change in ({"receipt_sha256": "0" * 64}, {"receipt": "does-not-exist.json"},
                       {"receipt_sha256": "invalid"}):
            result = self.run_cli([dict(row, **change)], "--evidence-root", str(self.root))
            self.assertEqual(result.returncode, 2)
            self.assertFalse(result.stdout)

    def test_receipt_paths_cannot_escape_through_absolute_parent_or_symlink_paths(self):
        row, = self.bound_rows(1)
        with tempfile.TemporaryDirectory() as outside:
            target = Path(outside) / "trace.json"
            target.write_text("external evidence", encoding="utf-8")
            link = self.root / "external-trace.json"
            link.symlink_to(target)
            self.addCleanup(link.unlink, missing_ok=True)
            for name in (str(target), "../trace.json", link.name):
                result = self.run_cli([dict(row, receipt=name)], "--evidence-root", str(self.root))
                self.assertEqual(result.returncode, 2, name)

    def test_strict_requires_evidence_root_and_bound_metadata(self):
        rows = self.bound_rows()
        self.assertEqual(self.run_cli(rows, "--require-comparative").returncode, 2)
        del rows[0]["manifest_sha256"]
        self.assertEqual(self.strict_cli(rows).returncode, 2)

    def test_legacy_and_bound_metadata_are_separate_without_sort_errors(self):
        row, = self.bound_rows(1)
        legacy = dict(self.row, trial="legacy")
        result = self.run_cli([legacy, dict(row, evidence="synthetic")])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(json.loads(result.stdout)["cohorts"]), 2)

    def test_missing_open_flow_remains_legacy_data_but_cannot_qualify(self):
        rows = self.bound_rows()
        for row in rows:
            del row["open_flow"]
        self.assertEqual(self.strict_cli(rows).returncode, 2)
        result = self.run_cli(rows, "--evidence-root", str(self.root))
        self.assertEqual(result.returncode, 0, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertTrue(group["has_30_verified_observations"])
        self.assertTrue(group["receipt_integrity_checked"])
        self.assertFalse(group["comparative_ready"])
        self.assertIsNone(group["cohort"]["open_flow"])
        self.assertIn("missing-bound-cohort-metadata", group["comparative_issues"])

    def test_declared_open_flow_must_be_a_nonempty_exact_label(self):
        row, = self.bound_rows(1)
        for value in (None, "", " ", " native-result-open", "native-result-open ", 1, []):
            with self.subTest(value=value):
                result = self.run_cli([dict(row, open_flow=value)])
                self.assertEqual(result.returncode, 2)
                self.assertIn("invalid open_flow", result.stderr)

    def test_unsupported_native_reuse_is_not_an_attempt_or_latency_sample(self):
        row, = self.bound_rows(1)
        row.update(surface="reused", outcome="unsupported",
                   reason="native reveal closes the search surface; same-surface reuse is unavailable")
        for key in ("first_correct_ms", "both_correct_ms", "verified_open_ms", "actions"):
            row.pop(key)
        result = self.strict_cli([row])
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual(group["cohort"]["open_flow"], "native-reveal-then-open")
        self.assertEqual((group["recorded"], group["attempted"], group["passed"], group["unsupported"]),
                         (1, 0, 0, 1))
        self.assertIsNone(group["error_rate"])
        self.assertIsNone(group["verified_open_ms"])
        self.assertFalse(group["comparative_ready"])

    def test_legacy_missing_validation_timeout_keeps_counts_without_new_qualification(self):
        rows = self.bound_rows()
        for row in rows:
            del row["post_validation_timeout_ms"]
        self.assertEqual(self.strict_cli(rows).returncode, 2)
        result = self.run_cli(rows, "--evidence-root", str(self.root))
        self.assertEqual(result.returncode, 0, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["recorded"], group["attempted"], group["passed"]), (30, 30, 30))
        self.assertTrue(group["has_30_verified_observations"])
        self.assertFalse(group["comparative_ready"])
        self.assertIsNone(group["cohort"]["post_validation_timeout_ms"])

    def test_validation_timeout_requires_a_positive_finite_numeric_duration(self):
        row, = self.bound_rows(1)
        for value in (None, 0, -1, True, False, "60000", float("nan"), float("inf"), 1_000_000_001):
            with self.subTest(value=value):
                result = self.run_cli([dict(row, post_validation_timeout_ms=value)])
                self.assertEqual(result.returncode, 2)
                self.assertFalse(result.stdout)
                self.assertIn("invalid post_validation_timeout_ms", result.stderr)
        self.assertEqual(self.run_cli([dict(row, post_validation_timeout_ms=0.5)]).returncode, 0)

    def test_validation_timeout_does_not_reclassify_setup_or_post_open_failures(self):
        rows = self.bound_rows(4)
        rows[1].update(outcome="not_run", reason="setup failed before search invocation")
        for key in ("first_correct_ms", "both_correct_ms", "verified_open_ms", "actions"):
            rows[1].pop(key)
        rows[2].update(outcome="failed", reason="post-validation timed out after the content was visibly open")
        rows[3].update(outcome="timeout", reason="task timed out after search invocation")
        result = self.strict_cli(rows)
        self.assertEqual(result.returncode, 1, result.stderr)
        group, = json.loads(result.stdout)["cohorts"]
        self.assertEqual((group["recorded"], group["attempted"], group["passed"], group["failed_attempts"]),
                         (4, 3, 1, 2))
        self.assertEqual((group["not_run"], group["timeouts"]), (1, 1))
        self.assertAlmostEqual(group["error_rate"], 2 / 3)
        self.assertEqual(group["verified_open_ms"]["count"], 1)
        self.assertEqual(rows[2]["verified_open_ms"], 30)


if __name__ == "__main__":
    unittest.main()
