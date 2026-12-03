#!/usr/bin/env python3
"""Exercise isolation, unavailable states and interrupted evidence preservation."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("search_runner", HERE / "run-search-benchmark.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class SearchRunner(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temporary = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        cls.root = Path(temporary.name)
        cls.output = cls.root / "preflight-output"
        cls.marker = cls.root / "unexpected-app-execution"
        cls.binary = cls.root / "jwm-files"
        cls.binary.write_text(f"#!/bin/sh\ntouch '{cls.marker}'\n", encoding="utf-8")
        cls.binary.chmod(0o700)
        cls.command = [sys.executable, str(HERE / "run-search-benchmark.py"),
                       "--output", str(cls.output), "--jwm-binary", str(cls.binary),
                       "--files", "10000", "--preflight-only", "--python", sys.executable]
        cls.result = subprocess.run(cls.command, capture_output=True, text=True, timeout=60)

    def test_preflight_retains_every_planned_state_without_fabricated_observations(self):
        self.assertEqual(self.result.returncode, 1, self.result.stderr)
        index = json.loads((self.output / "index.json").read_text())
        schedule = json.loads((self.output / "schedule.json").read_text())
        self.assertEqual(index["planned_samples_per_state"], 30)
        self.assertEqual(len(index["states"]), 6)
        self.assertEqual(len(schedule["states"]), 6)
        self.assertFalse(index["all_states_passed"])
        for state in index["states"]:
            cohort = self.output / state["directory"]
            rows = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["outcome"], "not_run")
            self.assertEqual(rows[0]["open_flow"], "native-result-open")
            self.assertIn("preflight-only", rows[0]["reason"])
            self.assertNotIn("verified_open_ms", rows[0])
            self.assertEqual(rows[0]["receipt_sha256"], runner.sha256(cohort / rows[0]["receipt"]))
            group, = state["summary"]["cohorts"]
            self.assertEqual((group["recorded"], group["attempted"], group["passed"]), (1, 0, 0))
            self.assertIsNone(group["error_rate"])
            self.assertIsNone(group["verified_open_ms"])
            self.assertTrue(group["receipt_integrity_checked"])
            self.assertFalse(group["comparative_ready"])
        self.assertIn("N/A", (self.output / "REPORT.md").read_text())

    def test_preflight_does_not_launch_the_app_for_version_or_configuration(self):
        self.assertFalse(self.marker.exists())

    def test_existing_output_cannot_be_overwritten(self):
        before = runner.sha256(self.output / "index.json")
        result = subprocess.run(self.command, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 2)
        self.assertIn("already exists", result.stderr)
        self.assertEqual(runner.sha256(self.output / "index.json"), before)

    def test_profiles_are_distinct_and_inherit_no_desktop_or_credentials(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            with mock.patch.dict(os.environ, {"DISPLAY": ":0", "WAYLAND_DISPLAY": "wayland-real",
                                              "DBUS_SESSION_BUS_ADDRESS": "unix:path=/real-session",
                                              "HOME": "/real-home", "SECRET_TEST_TOKEN": "do-not-inherit"}):
                profile, config, env = runner.private_profile(cohort)
            for forbidden in ("DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "SECRET_TEST_TOKEN"):
                self.assertNotIn(forbidden, env)
            for key in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                self.assertTrue(Path(env[key]).is_relative_to(profile))
                self.assertEqual(Path(env[key]).stat().st_mode & 0o777, 0o700)
            self.assertNotIn("/usr/share/dbus-1/services", config.read_text())
            self.assertNotIn("Tracker", config.read_text())
            allowed = {"org.a11y.Bus.service", "org.a11y.atspi.Registry.service"}
            self.assertTrue({path.name for path in (profile / "services").iterdir()} <= allowed)

    def test_interrupted_jsonl_preserves_original_bytes_and_complete_attempts(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            raw = b'{"trial":"completed","outcome":"timeout"}\n{"trial":"interrupted"'
            (cohort / "trials.jsonl").write_bytes(raw)
            recovery = runner.preserve_interrupted_trials(cohort)
            self.assertEqual(recovery["complete_rows"], 1)
            self.assertEqual(len(recovery["invalid_lines"]), 1)
            self.assertEqual((cohort / recovery["original"]).read_bytes(), raw)
            runner.record_driver_interruption(cohort, {"run_id": "test"},
                                              {"started": True, "returncode": -9})
            rows = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
            self.assertEqual([row["outcome"] for row in rows], ["timeout", "driver_interrupted"])
            self.assertEqual(rows[1]["query_started"], "unknown")
            self.assertNotIn("verified_open_ms", rows[1])

    def test_first_truncated_query_is_unknown_without_any_complete_row(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            raw = b'{"trial":"first"'
            (cohort / "trials.jsonl").write_bytes(raw)
            runner.record_driver_interruption(cohort, {"run_id": "test"},
                                              {"started": True, "returncode": -9})
            row, = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
            trace = json.loads((cohort / row["receipt"]).read_text())
            self.assertEqual((row["outcome"], row["query_started"]), ("driver_interrupted", "unknown"))
            self.assertEqual(trace["evidence"]["recovered_trials"]["complete_rows"], 0)
            self.assertEqual((cohort / "trials.interrupted.raw.jsonl").read_bytes(), raw)
            self.assertEqual(row["receipt_sha256"], runner.sha256(cohort / row["receipt"]))

    def test_cleanup_error_preserves_completed_records_without_an_extra_failed_query(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            raw = b'{"trial":"done","outcome":"observed"}\n'
            (cohort / "trials.jsonl").write_bytes(raw)
            runner.record_driver_interruption(cohort, {"run_id": "test"},
                                              {"started": True, "returncode": 2})
            updated = (cohort / "trials.jsonl").read_bytes()
            self.assertTrue(updated.startswith(raw))
            rows = [json.loads(line) for line in updated.splitlines()]
            self.assertEqual([row["outcome"] for row in rows], ["observed", "driver_interrupted"])

    def test_failed_spawn_is_a_known_not_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            result = runner.run_child([str(cohort / "missing-driver")],
                                      cohort, runner.clean_environment(), 1)
            self.assertIs(result["started"], False)
            runner.record_driver_interruption(cohort, {"run_id": "test"}, result)
            row, = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
            self.assertEqual(row["outcome"], "not_run")
            self.assertNotIn("query_started", row)

    def test_report_marks_unknown_attempt_total_and_error_rate(self):
        index = json.loads((self.output / "index.json").read_text())
        group = index["states"][0]["summary"]["cohorts"][0]
        group.update(attempt_count_complete=False, total_attempted=None, attempted=30,
                     error_rate=None, driver_interruptions=1,
                     outcome_counts={"passed": 30, "driver_interrupted": 1})
        with tempfile.TemporaryDirectory() as temporary:
            runner.write_report(Path(temporary), index)
            text = (Path(temporary) / "REPORT.md").read_text()
        self.assertIn("30 known; total unknown", text)
        self.assertIn("unknown (driver interrupted)", text)

    def test_watchdog_keeps_child_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            result = runner.run_child([sys.executable, "-u", "-c",
                                       "import time; print('started'); time.sleep(10)"],
                                      cohort, runner.clean_environment(), 0.2)
            self.assertTrue(result["watchdog_timeout"])
            self.assertIs(result["started"], True)
            self.assertNotEqual(result["returncode"], 0)
            self.assertIn("started", (cohort / "driver.stdout.log").read_text())

    def test_exit_one_without_completion_marker_is_an_unknown_interruption(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            config = {"app": "jwm-files", "surface": "fresh", "metadata": {"run_id": "test"}}
            original = b'{"trial":"completed","outcome":"observed"}\n'
            (cohort / "trials.jsonl").write_bytes(original)
            result = runner.run_child([sys.executable, "-c", "raise RuntimeError('simulated cleanup exception')"],
                                      cohort, runner.clean_environment(), 2)
            self.assertEqual(result["returncode"], 1)
            self.assertFalse(runner.finalize_child(cohort, config, result))
            rows = [json.loads(line) for line in (cohort / "trials.jsonl").read_bytes().splitlines()]
            self.assertEqual([row["outcome"] for row in rows], ["observed", "driver_interrupted"])
            self.assertEqual(rows[-1]["query_started"], "unknown")
            self.assertFalse(result["native_completion"]["valid"])

    def test_normal_completion_preserves_known_failures_and_successes(self):
        for returncode, outcome in ((1, "timeout"), (0, "observed")):
            with self.subTest(returncode=returncode), tempfile.TemporaryDirectory() as temporary:
                cohort = Path(temporary)
                config = {"app": "nemo", "surface": "fresh", "metadata": {"run_id": "test"}}
                original = (json.dumps({"trial": "known-query", "outcome": outcome}) + "\n").encode()
                (cohort / "trials.jsonl").write_bytes(original)
                marker = {"schema": "jwm-search-native-completion-1", "run_id": "test",
                          "app": "nemo", "surface": "fresh", "returncode": returncode,
                          "outside_task_clock": True}
                code = ("import sys; from pathlib import Path; "
                        "Path(sys.argv[1]).write_text(sys.argv[2]); sys.exit(int(sys.argv[3]))")
                result = runner.run_child([sys.executable, "-c", code, str(cohort / "native-completion.json"),
                                           json.dumps(marker), str(returncode)],
                                          cohort, runner.clean_environment(), 2)
                self.assertTrue(runner.finalize_child(cohort, config, result))
                self.assertEqual((cohort / "trials.jsonl").read_bytes(), original)
                self.assertTrue(result["native_completion"]["valid"])
                self.assertEqual(result["native_completion"]["receipt_sha256"],
                                 runner.sha256(cohort / "native-completion.json"))

    def test_completion_marker_cannot_authorize_a_different_run_or_returncode(self):
        for change in ({"run_id": "another-run"}, {"app": "nautilus"}, {"surface": "reused"},
                       {"returncode": 0}, {"returncode": True}, {"outside_task_clock": False}):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as temporary:
                cohort = Path(temporary)
                config = {"app": "nemo", "surface": "fresh", "metadata": {"run_id": "test"}}
                (cohort / "trials.jsonl").write_text('{"trial":"known","outcome":"timeout"}\n')
                marker = {"schema": "jwm-search-native-completion-1", "run_id": "test",
                          "app": "nemo", "surface": "fresh", "returncode": 1,
                          "outside_task_clock": True, **change}
                runner.write_json(cohort / "native-completion.json", marker)
                result = {"started": True, "returncode": 1, "watchdog_timeout": False}
                self.assertFalse(runner.finalize_child(cohort, config, result))
                rows = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
                self.assertEqual([row["outcome"] for row in rows], ["timeout", "driver_interrupted"])

    def test_invalid_plan_is_rejected_before_creating_output(self):
        output = self.root / "invalid-output"
        result = subprocess.run([sys.executable, HERE / "run-search-benchmark.py", "--output", output,
                                 "--samples", "31", "--max-attempts", "30"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertFalse(output.exists())

    def test_long_runtime_paths_are_detected_before_launch(self):
        short = runner.runtime_socket_budget(Path("/tmp/sb/state/profile"))
        long = runner.runtime_socket_budget(Path("/tmp") / ("x" * 90) / "profile")
        self.assertTrue(short["available"])
        self.assertFalse(long["available"])
        self.assertGreater(long["required_bytes"], long["maximum_bytes"])


if __name__ == "__main__":
    unittest.main()
