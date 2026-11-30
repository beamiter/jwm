"""Offline regressions for exact-commit Actions verification."""

import importlib.util
import io
from pathlib import Path
import unittest
from unittest.mock import patch
from urllib.error import HTTPError

spec = importlib.util.spec_from_file_location(
    "receipts", Path(__file__).with_name("check-rust-preflight-runs.py")
)
receipts = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receipts)

SHA = "f" * 40
WORKFLOW = "wayland-terminal-acceptance.yml"
RUN = dict(id=11, run_attempt=2, path=f".github/workflows/{WORKFLOW}", head_sha=SHA,
           head_branch="master", event="push", status="completed", conclusion="success",
           html_url="run/11")
JOB = dict(name="acceptance (wayland-winit)", head_sha=SHA, run_id=11, run_attempt=2,
           status="completed", conclusion="success", html_url="jobs/42",
           steps=[dict(name="Drive Files into a real Wayland terminal", conclusion="success"),
                  dict(name="Drive a physical Files drag between two nested Wayland windows",
                       conclusion="success")])


class ReceiptTests(unittest.TestCase):
    def inspect(self, runs, jobs=None):
        def pages(repo, endpoint, key, deadline):
            if key == "workflow_runs":
                return runs
            self.assertEqual(endpoint, "runs/11/attempts/2/jobs?per_page=100")
            self.assertIsNotNone(jobs, "unexpected job lookup")
            return jobs

        with patch.object(receipts, "pages", pages), patch.dict(
            receipts.REQUIRED, {WORKFLOW: receipts.REQUIRED[WORKFLOW]}, clear=True
        ):
            return receipts.inspect("beamiter/jwm", SHA, "master", "push", {})

    def test_other_sha_ref_or_event_cannot_supply_the_missing_run(self):
        self.assertEqual(self.inspect([RUN], [JOB])[0], 0)
        other = [RUN | {"head_sha": "a" * 40}, RUN | {"event": "pull_request"},
                 RUN | {"head_branch": "ci/rust-preflight"}]
        status, report = self.inspect(other)
        self.assertEqual(status, 2)
        self.assertIn(f"missing  .github/workflows/{WORKFLOW}", report)

    def test_partial_rerun_cannot_borrow_a_job(self):
        status, report = self.inspect([RUN], [])
        self.assertEqual(status, 1)
        self.assertIn("missing job: acceptance (wayland-winit)", report)
        for wrong in ({"run_attempt": 1}, {"head_sha": "a" * 40}, {"run_id": 10}):
            with self.subTest(wrong=wrong):
                with self.assertRaisesRegex(ValueError, "another SHA, run or attempt"):
                    self.inspect([RUN], [JOB | wrong])

    def test_successful_job_with_skipped_native_drag_fails(self):
        first, drag = JOB["steps"]
        skipped = JOB | {"steps": [first, drag | {"conclusion": "skipped"}]}
        status, report = self.inspect([RUN], [skipped])
        self.assertEqual(status, 1)
        self.assertIn(f"{drag['name']}: skipped", report)

    def test_newer_running_run_supersedes_old_success(self):
        latest = RUN | {"id": 12, "html_url": "run/12", "status": "in_progress", "conclusion": None}
        for order in ([RUN, latest], [latest, RUN]):
            status, report = self.inspect(order)
            self.assertEqual(status, 2)
            self.assertIn("in_progress", report)
            self.assertIn("run/12", report)

    def test_rate_limit_recovers_within_budget_and_permission_denial_does_not_retry(self):
        def forbidden(headers):
            return HTTPError("https://api.github.com/", 403, "Forbidden", headers, None)

        exhausted = {"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": "1042", "Retry-After": "5"}
        with (
            patch.object(receipts.time, "monotonic", side_effect=[10, 10, 52]),
            patch.object(receipts.time, "time", return_value=1000),
            patch.object(receipts.time, "sleep") as sleep,
            patch.object(receipts, "urlopen", side_effect=[forbidden(exhausted), io.BytesIO(b"[]")]),
        ):
            self.assertEqual(receipts.fetch_page("request", 80), [])
            sleep.assert_called_once_with(42)

        for headers, deadline, error in [(exhausted, 21, OSError), ({}, 100, HTTPError)]:
            with (
                self.subTest(headers=headers),
                patch.object(receipts.time, "monotonic", return_value=20),
                patch.object(receipts.time, "time", return_value=1000),
                patch.object(receipts.time, "sleep") as sleep,
                patch.object(receipts, "urlopen", side_effect=forbidden(headers)) as fetch,
            ):
                with self.assertRaises(error) as caught:
                    receipts.fetch_page("request", deadline)
                self.assertIs(type(caught.exception), error)
                fetch.assert_called_once()
                sleep.assert_not_called()


if __name__ == "__main__":
    unittest.main()
