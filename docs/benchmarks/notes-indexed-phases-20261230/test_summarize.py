import json
import unittest
from summarize import COUNTS, summarize


def receipts():
    for q, count in COUNTS.items():
        for i in range(16):
            control = i % 4 >= 2
            phases = None if control else dict(setup_ms=1., reconcile_ms=3., query_ms=4., commit_ms=1.,
                validation_attempts=count, validation_samples=min(count,4)+max(0,count-1)//32,
                validation_sample_ms=.5 if count else 0.)
            yield f"NOTES_PHASES,{i},"+json.dumps(dict(query=q, matches=count, control=control,
                warmup=i<4, baseline_ms=10., candidate_ms=11., phases=phases))


class SummaryTests(unittest.TestCase):
    def test_complete(self):
        lines = list(receipts())
        lines[0] = "test notes_search::tests::benchmark_indexed_scan_phases ... " + lines[0]
        result = summarize(lines)["queries"]
        self.assertEqual(result["x"]["profiled_total_ms"]["n"], 6)
        self.assertEqual(result["z"]["validation_samples_per_run"], 4)
        self.assertNotIn("validation_sample_mean_us", result["q"])

    def test_rejection(self):
        lines = list(receipts())
        for bad in (lines[:-1], lines+[lines[0]],
                    [lines[0].replace('"matches": 2047', '"matches": 2048')]+lines[1:],
                    [lines[0].replace('"query_ms": 4.0','"query_ms": 50.0')]+lines[1:],
                    [lines[0].replace('"validation_samples": 67','"validation_samples": 1')]+lines[1:]):
            with self.assertRaises(ValueError):
                summarize(bad)
