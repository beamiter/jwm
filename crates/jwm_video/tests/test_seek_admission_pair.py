import unittest

from seek_admission_pair import compare
from seek_pair_receipt import summarize
from test_seek_pair_receipt import fixture


def report(arm):
    rows = fixture()
    return dict(capture_backend="xgetimage", binary_sha256=("a" if arm == "baseline" else "b")*64,
                source_sha256="c"*64, receipts=rows, summary=summarize(rows),
                burst=dict(submissions=20, start_frame=10, target_frame=60,
                           observed_frame=60, source=0, position_us=2_400_000,
                           paused=True, same_track=True, same_window=True, stable_final=True,
                           input_span_ms=40, final_verified_ms=60))


class AdmissionPairTests(unittest.TestCase):
    def test_exact_abba(self):
        rows = [report(arm) for arm in ("baseline", "candidate", "candidate", "baseline")]
        result = compare(rows)
        for routes in result.values():
            self.assertEqual(len(routes), 4)
            for value in routes.values():
                self.assertEqual(value["verified"]["count"], 12)
                self.assertEqual(value["position_ready"]["p50_ms"], 1.5)

    def test_reject_wrong_observer_build_fixture_and_incomplete(self):
        rows = [report(arm) for arm in ("baseline", "candidate", "candidate", "baseline")]
        for variant in (rows[:-1], [rows[0]]*4, [rows[0], rows[1], rows[0], rows[3]],
                        [rows[0], {**rows[1], "source_sha256": "d"*64}, rows[2], rows[3]],
                        [rows[0], {**rows[1], "capture_backend": "import"}, rows[2], rows[3]],
                        [rows[0], {**rows[1], "receipts": fixture()[:-1]}, rows[2], rows[3]],
                        [rows[0], {**rows[1], "burst": {}}, rows[2], rows[3]],
                        [rows[0], {**rows[1], "burst": {**rows[1]["burst"], "observed_frame": 59}}, rows[2], rows[3]]):
            with self.assertRaises(ValueError):
                compare(variant)
