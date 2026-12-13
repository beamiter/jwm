#!/usr/bin/env python3
"""Offline tests for the X11 workload counter and swap-window checks."""

import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location("private_perf", Path(__file__).with_name("test-private-perf.py"))
PERF = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PERF)


class RequiredRecordingTests(unittest.TestCase):
    def test_skip_preserves_the_compositor_reason(self):
        sample = {"status": "skipped", "reason": "IPC response read timed out"}
        with self.assertRaisesRegex(RuntimeError, "IPC response read timed out"):
            PERF.require_recorded({"scenarios": {"steady_frame": sample}}, 1800)
        with self.assertRaisesRegex(RuntimeError, "missing sample"):
            PERF.require_recorded({}, 1800)

    def test_only_a_complete_steady_window_counts(self):
        sample = {"status": "recorded", "metrics": {"frame_samples": 1800.0}}
        result = {"scenarios": {"steady_frame": sample}}
        PERF.require_recorded(result, 1800)
        for count in (None, True, 1799, 2100, "1800"):
            with self.subTest(count=count), self.assertRaises(RuntimeError):
                sample["metrics"]["frame_samples"] = count
                PERF.require_recorded(result, 1800)


class ProcessCounterTests(unittest.TestCase):
    def setUp(self):
        self.before = {"start_ticks": 1, "ticks": 80}
        self.after = {"start_ticks": 1, "ticks": 133}

    def test_denominator_includes_all_counted_frames(self):
        with patch.object(PERF.os, "sysconf", return_value=100):
            result = PERF.workload_counters(42, self.before, self.after, 100, 120)
        self.assertEqual(result["cpu_ticks"], 53)
        self.assertEqual(result["cpu_ms_per_counted_frame"], 26.5)

    def test_no_denominator_cannot_report_zero_cost(self):
        for start, end in [(None, 42), (10, None), (3, 0), (3, 3)]:
            with self.subTest(start=start, end=end):
                result = PERF.workload_counters(42, self.before, self.after, start, end)
                self.assertIsNone(result["cpu_ms_per_counted_frame"])

    def test_clock_regression_and_process_replacement_fail(self):
        for after in [dict(self.after, ticks=79), dict(self.after, start_ticks=2)]:
            with self.assertRaises(RuntimeError):
                PERF.workload_counters(42, self.before, after, 20, 40)


class SwapWindowTests(unittest.TestCase):
    def setUp(self):
        self.raw = {"frame_time": {"avg_ms": 10.0}}
        self.result = {"scenarios": {}}
        for raw, scenario, prefix, kind, value, count in (
            ("cadence", "frame_cadence", "interval", "x11_swap_return", 12.5, 89),
            ("swap_duration", "swap_duration", "swap", "x11_swap_call", 2.0, 90),
        ):
            stats = dict.fromkeys(("avg_ms", "p50_ms", "p95_ms", "p99_ms"), value)
            self.raw[raw] = dict(stats, measurement_kind=kind, count=count)
            metrics = {f"{prefix}_{name}": v for name, v in stats.items()}
            metrics[f"{prefix}_samples"] = count
            self.result["scenarios"][scenario] = {
                "status": "recorded", "measurement": {"measurement_kind": kind}, "metrics": metrics,
            }
        self.raw["cadence"]["fps_avg"] = 80.0
        self.result["scenarios"]["frame_cadence"]["metrics"]["cadence_hz"] = 80.0
        self.raw["zones"] = {
            name: dict(count=90, min_ms=0., avg_ms=1., p50_ms=1., p95_ms=2., p99_ms=3., max_ms=4.)
            for name in ("prepare", "textures", "background", "shadows", "windows",
                         "effects", "overlays", "snapshot", "swap")
        }
        self.raw["zones"]["swap"]["avg_ms"] = 2.

    def check(self):
        PERF.check_swap_window(self.raw, 90, self.result)

    def test_adjacent_swaps_exclude_warmup(self):
        self.check()
        self.raw["cadence"]["count"] = 90
        with self.assertRaises(RuntimeError):
            self.check()

    def test_raw_and_reported_measurements_must_match(self):
        self.result["scenarios"]["swap_duration"]["metrics"]["swap_p95_ms"] = 1.
        with self.assertRaises(RuntimeError):
            self.check()

    def test_stage_times_must_fit_and_match_their_clocks(self):
        for name, key, value in (("prepare", "avg_ms", 2.), ("textures", "count", 89),
                                 ("effects", "max_ms", float("inf")), ("swap", "avg_ms", 1.),
                                 ("snapshot", "p99_ms", 1.)):
            with self.subTest(name=name, key=key):
                with patch.dict(self.raw["zones"][name], {key: value}):
                    with self.assertRaises(RuntimeError):
                        self.check()


if __name__ == "__main__":
    unittest.main()
