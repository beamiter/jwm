"""Contract tests for the benchmark driver, using bounded synthetic receipts."""
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
from types import SimpleNamespace

loader = importlib.machinery.SourceFileLoader("files_benchmark", str(Path(__file__).with_name("jwm-files-benchmark")))
spec = importlib.util.spec_from_loader(loader.name, loader)
bench = importlib.util.module_from_spec(spec)
loader.exec_module(bench)


class Receipts(unittest.TestCase):
    def test_explicit_sizes_include_million_without_implicit_expansion(self):
        self.assertEqual(bench.entries_csv("1000000"), [1000000])
        self.assertEqual(bench.entries_csv("100,1000000"), [100, 1000000])
        for raw in ("", "100,100", "0", "1000001", "1e6"):
            with self.assertRaises(Exception):
                bench.entries_csv(raw)

    def provider(self):
        return [dict(type="sample", scope="local_provider", strategy=strategy,
                     entries=1000000, sample=sample, complete_ms=sample + 0.5,
                     prefix_ready_ms=sample / 2 if strategy == "staged" else None,
                     validated=True)
                for strategy in ("eager", "staged") for sample in range(1, 6)]

    def test_provider_requires_exact_validated_requested_grid(self):
        rows = self.provider()
        self.assertEqual(len(bench.provider_samples("\n".join(map(json.dumps, rows)), [1000000], 5)), 10)
        for invalid in (rows[:-1], rows + rows[:1], [dict(row, validated=False) for row in rows],
                        [dict(row, entries=100000) for row in rows],
                        [dict(row, complete_ms=float("nan")) for row in rows]):
            with self.assertRaises(ValueError):
                bench.provider_samples("\n".join(map(json.dumps, invalid)), [1000000], 5)

    def ui(self):
        return "\n".join(f"files-list-sample sample={sample} entries=1000000 {field}={value}"
                         for sample in range(1, 6)
                         for field, value in (("first_correct_paint_ms", 2.5),
                                              ("committed_paint_ms", 5.5),
                                              ("process_peak_rss_kib", 12345)))

    def test_ui_keeps_distinct_paint_and_child_memory_receipts(self):
        rows = bench.ui_samples(self.ui(), 1000000, 5)
        self.assertEqual(rows[0], dict(first_correct_paint_ms=2.5, committed_paint_ms=5.5,
                                      process_peak_rss_kib=12345.0))
        for invalid in (self.ui() + "\n" + self.ui().splitlines()[0],
                        self.ui().replace("entries=1000000", "entries=100000"),
                        "\n".join(self.ui().splitlines()[:-1]),
                        self.ui().replace("process_peak_rss_kib=12345", "process_peak_rss_kib=0")):
            with self.assertRaises(ValueError):
                bench.ui_samples(invalid, 1000000, 5)

    def test_switches_accept_libtest_status_prefix_on_first_receipt(self):
        rows = [f"files-switch-sample switch={sample} latency_ms=1.25"
                for sample in range(1, 1001)]
        rows[0] = f"test bench_ui::directory_switch_benchmark ... {rows[0]}"
        rows.append("files-switch-result sequential=1000 burst_requests=1000 "
                    "burst_commits=100 stale_events=0 process_peak_rss_kib=12345")
        values, witness = bench.switch_samples("\n".join(rows))
        self.assertEqual(len(values), 1000)
        self.assertEqual(witness["process_peak_rss_kib"], 12345)

    def test_switches_require_all_ordered_samples_and_zero_stale_witness(self):
        rows = [f"files-switch-sample switch={n} latency_ms=1.25" for n in range(1, 1001)]
        witness = "files-switch-result sequential=1000 burst_requests=1000 burst_commits=100 stale_events=0 process_peak_rss_kib=12345"
        values, result = bench.switch_samples("\n".join(rows + [witness]))
        self.assertEqual(len(values), 1000)
        self.assertEqual(result["stale_events"], 0)
        for invalid in (rows[:-1] + [witness], list(reversed(rows)) + [witness],
                        rows + [witness.replace("stale_events=0", "stale_events=1")]):
            with self.assertRaises(ValueError):
                bench.switch_samples("\n".join(invalid))

    def test_scroll_is_explicit_and_requires_exact_positive_intervals(self):
        raw = "\n".join(f"files-scroll-sample frame={n} entries=1000000 frame_interval_ms=16.667" for n in range(1, 61))
        self.assertEqual(len(bench.scroll_samples(raw, 1000000, 60)), 60)
        self.assertEqual(bench.scroll_samples("", 1000000, 0), [])
        for invalid in (raw, raw + "\n" + raw.splitlines()[0]):
            with self.assertRaises(ValueError):
                bench.scroll_samples(invalid, 1000000, 0 if invalid == raw else 60)
        with self.assertRaises(ValueError):
            bench.scroll_samples(raw.replace("16.667", "nan"), 1000000, 60)

    def test_command_receipts_hash_raw_logs_and_capture_optional_peak(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            (output / "raw").mkdir()
            raw, receipt = bench.run(["python3", "-c", "print('fixture')"], "smoke", output,
                                     dict(bench.os.environ), 5, memory=True)
            self.assertEqual(raw, "fixture\n")
            self.assertEqual(receipt["exit_code"], 0)
            self.assertEqual(receipt["stdout_sha256"], bench.digest(output / receipt["stdout"]))
            if receipt["peak_rss"]["available"]:
                self.assertGreater(receipt["peak_rss"]["kib"], 0)
            with self.assertRaises(bench.RunFailure) as failed:
                bench.run(["python3", "-c", "raise SystemExit(7)"], "failed", output,
                          dict(bench.os.environ), 5)
            self.assertEqual(failed.exception.receipt["exit_code"], 7)


class Finalization(unittest.TestCase):
    HEAD = "a" * 40

    def report(self):
        return {"status": "passed", "source_sha256_before": {"source.rs": "same"},
                "environment": {"git": {"exit_code": 0, "stdout": self.HEAD}}}

    def finalize(self, report, output, owned, head=None, remove=None):
        with mock.patch.object(bench, "source_snapshot", return_value={"source.rs": "same"}), \
             mock.patch.object(bench, "probe", return_value=head or {"exit_code": 0, "stdout": self.HEAD}), \
             mock.patch.object(bench.shutil, "rmtree", side_effect=remove):
            bench.finalize_report(report, output, owned)
        return json.loads((output / "report.json").read_text())

    def test_report_is_written_only_after_both_owned_cleanups(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            fixtures, runtime = output / "fixtures", output / "runtime"
            observed = []
            def remove(path):
                self.assertFalse((output / "report.json").exists())
                observed.append(path)
            report = self.finalize(self.report(), output,
                [(fixtures, "fixtures"), (runtime, "Wayland")], remove=remove)
            self.assertEqual(observed, [fixtures, runtime])
            self.assertEqual(report["status"], "passed")
            self.assertTrue(all(row["success"] for row in report["cleanup"]))
            self.assertEqual(report["git_head_after"]["stdout"], self.HEAD)

    def test_cleanup_failure_cannot_leave_a_passed_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            report = self.finalize(self.report(), output,
                [(output / "fixtures", "fixtures"), (output / "runtime", "Wayland")],
                remove=[PermissionError("blocked cleanup"), None])
            self.assertEqual(report["status"], "incomplete")
            self.assertFalse(report["cleanup"][0]["success"])
            self.assertTrue(report["cleanup"][1]["success"])
            self.assertIn("blocked cleanup", report["cleanup"][0]["error"])

    def test_missing_nested_entry_is_not_success_while_owned_root_remains(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            fixtures = output / "fixtures"
            fixtures.mkdir()
            report = self.finalize(self.report(), output, [(fixtures, "fixtures")],
                                   remove=FileNotFoundError("nested entry disappeared"))
            self.assertEqual(report["status"], "incomplete")
            self.assertFalse(report["cleanup"][0]["success"])
            self.assertTrue(fixtures.exists())

    def test_final_report_is_atomically_published_as_complete_json(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            replace = bench.os.replace
            observed = []
            def publish(source, target):
                self.assertFalse(Path(target).exists())
                observed.append(json.loads(Path(source).read_text()))
                replace(source, target)
            with mock.patch.object(bench.os, "replace", side_effect=publish):
                report = self.finalize(self.report(), output, [])
            self.assertEqual(len(observed), 1)
            self.assertEqual(observed[0], report)
            self.assertEqual(report["status"], "passed")
            self.assertEqual([path.name for path in output.iterdir()], ["report.json"])

    def test_head_change_or_unverified_head_invalidates_success(self):
        for head in ({"exit_code": 0, "stdout": "b" * 40},
                     {"exit_code": 1, "stderr": "not a repository"}):
            with self.subTest(head=head), tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary)
                report = self.finalize(self.report(), output, [], head=head)
                self.assertEqual(report["status"], "incomplete")
                self.assertIn("HEAD", report["error"])

    def test_timeout_leader_exit_race_still_has_failed_command_receipt(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            (output / "raw").mkdir()
            process = mock.Mock(pid=12345)
            process.wait.side_effect = [bench.subprocess.TimeoutExpired(["fake"], 1), 0]
            with mock.patch.object(bench.subprocess, "Popen", return_value=process), \
                 mock.patch.object(bench.os, "killpg", side_effect=ProcessLookupError):
                with self.assertRaises(bench.RunFailure) as failed:
                    bench.run(["fake"], "timeout", output, {}, 1)
            self.assertEqual(failed.exception.receipt["exit_code"], 0)
            self.assertIn("timed out", failed.exception.receipt["failure"])
            self.assertTrue((output / failed.exception.receipt["stdout"]).is_file())

    def test_wayland_parent_is_owned_and_cleaned_even_on_build_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "result"
            invoked = []
            def fail(command, label, out, environment, timeout, **kwargs):
                invoked.append(environment["JWM_FILES_BENCH_WAYLAND_RUNTIME_PARENT"])
                raise bench.RunFailure("mock build failure", {"exit_code": 1})
            metadata = SimpleNamespace(stdout=json.dumps({"target_directory": str(Path(temporary) / "target")}))
            with mock.patch.object(bench.sys, "argv", ["benchmark", "--suite", "ui", "--samples", "5", "--ui-backend", "wayland", "--output", str(output)]), \
                 mock.patch.object(bench, "source_snapshot", return_value={}), \
                 mock.patch.object(bench, "probe", return_value={"exit_code": 0, "stdout": self.HEAD}), \
                 mock.patch.object(bench.subprocess, "run", return_value=metadata), \
                 mock.patch.object(bench, "run", side_effect=fail):
                self.assertEqual(bench.main(), 1)
            report = json.loads((output / "report.json").read_text())
            self.assertEqual(len(invoked), 1)
            runtime = Path(invoked[0])
            self.assertEqual(runtime.parent, Path("/tmp"))
            self.assertTrue(runtime.name.startswith("jwm-files-bench-"))
            self.assertFalse(runtime.exists())
            self.assertEqual(len(report["cleanup"]), 2)
            self.assertTrue(all(row["success"] for row in report["cleanup"]))
            self.assertEqual(report["status"], "failed")


if __name__ == "__main__":
    unittest.main()
