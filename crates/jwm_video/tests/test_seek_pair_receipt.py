import copy
import unittest

from seek_pair_receipt import PLAN, summarize


def fixture():
    return [dict(index=i, start_frame=a, target_frame=b, arm=arm,
                 observed_frame=b, source=0, position_us=b * 40_000,
                 paused=True, same_track=True, same_window=True, dispatch_ms=1,
                 sample_start_ms=2, sample_end_ms=3, verified_ms=4)
            for i, (a, b, arm) in enumerate(PLAN)]


class SeekPairReceiptTests(unittest.TestCase):
    def test_complete_matrix(self):
        summary = summarize(fixture())
        self.assertEqual(len(summary), 4)
        self.assertTrue(all(row == dict(count=6, p50_ms=4, p95_nearest_rank_ms=4)
                            for row in summary.values()))

    def test_reject_wrong_frame_source_or_owner(self):
        for key, value in (("observed_frame", 59), ("source", 1), ("same_track", False),
                           ("same_window", False), ("paused", 1), ("position_us", 0)):
            with self.subTest(key=key):
                rows = fixture()
                rows[0][key] = value
                with self.assertRaises(ValueError):
                    summarize(rows)

    def test_reject_clock_and_matrix_errors(self):
        for key, value in (("dispatch_ms", -1), ("sample_start_ms", .5),
                           ("sample_end_ms", float("nan")), ("verified_ms", 1),
                           ("arm", "scale"), ("index", 1)):
            with self.subTest(key=key):
                rows = fixture()
                rows[0][key] = value
                with self.assertRaises(ValueError):
                    summarize(rows)
        for rows in (fixture()[:-1], fixture() + fixture()[:1],
                     [copy.deepcopy(fixture()[0])] * len(PLAN)):
            with self.assertRaises(ValueError):
                summarize(rows)
