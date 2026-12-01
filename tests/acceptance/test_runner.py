"""Regressions for acceptance evidence parsing and publication."""
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import tempfile
import sys
import unittest

path = Path(__file__).with_name("jwm-files-acceptance")
loader = importlib.machinery.SourceFileLoader("files_acceptance", str(path))
spec = importlib.util.spec_from_loader(loader.name, loader)
runner = importlib.util.module_from_spec(spec)
loader.exec_module(runner)


class EvidenceTests(unittest.TestCase):
    def test_rust_counts_accumulate_each_binary_and_preserve_ignored(self):
        log = "test result: ok. 5 passed; 0 failed; 2 ignored; 0 measured; 3 filtered out\n"
        log += "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        self.assertEqual(runner.rust_counts(log), {
            "passed": 6, "failed": 1, "ignored": 2, "measured": 0, "filtered_out": 3})

    def test_empty_or_unexecuted_output_has_no_test_evidence(self):
        self.assertEqual(runner.rust_counts("Compiling example"), {})
        self.assertEqual(runner.python_counts("OK"), {})

    def test_python_skips_and_failures_are_visible(self):
        counts = runner.python_counts("Ran 7 tests in 0.1s\nFAILED (failures=1, errors=2, skipped=3)")
        self.assertEqual(counts, {"tests_run": 7, "failures": 1, "errors": 2, "skipped": 3})

    def test_zero_executed_tests_never_pass_acceptance(self):
        definition = {"command": [sys.executable, "-c", "print('Ran 0 tests in 0.0s\\nOK')"],
                      "scope": "test", "coverage": "Empty test command"}
        with tempfile.TemporaryDirectory() as temporary:
            record = runner.run_suite("empty", definition, Path(temporary), {})
        self.assertEqual(record["outcome"], "incomplete")

    def test_zero_executed_rust_tests_never_pass_acceptance(self):
        definition = {"command": [sys.executable, "-c", "print('test result: ok. 0 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out')"],
                      "scope": "test", "coverage": "All checks ignored"}
        with tempfile.TemporaryDirectory() as temporary:
            record = runner.run_suite("core", definition, Path(temporary), {})
        self.assertEqual(record["outcome"], "incomplete")

    def test_report_replacement_preserves_complete_json(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "nested" / "report.json"
            runner.atomic_json(path, {"schema_version": 1, "outcome": "running"})
            runner.atomic_json(path, {"schema_version": 1, "outcome": "failed"})
            self.assertEqual(json.loads(path.read_text())["outcome"], "failed")
            self.assertEqual(list(path.parent.iterdir()), [path])


if __name__ == "__main__":
    unittest.main()
