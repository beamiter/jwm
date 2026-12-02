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
            runner.record_status(cohort, {"run_id": "test"}, "failed", "driver killed", recovery, "watchdog")
            rows = [json.loads(line) for line in (cohort / "trials.jsonl").read_text().splitlines()]
            self.assertEqual([row["outcome"] for row in rows], ["timeout", "failed"])
            self.assertEqual(rows[1]["reason"], "driver killed")

    def test_watchdog_keeps_child_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            cohort = Path(temporary)
            result = runner.run_child([sys.executable, "-u", "-c",
                                       "import time; print('started'); time.sleep(10)"],
                                      cohort, runner.clean_environment(), 0.2)
            self.assertTrue(result["watchdog_timeout"])
            self.assertNotEqual(result["returncode"], 0)
            self.assertIn("started", (cohort / "driver.stdout.log").read_text())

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
