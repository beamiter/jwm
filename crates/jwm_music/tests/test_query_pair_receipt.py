import copy
import unittest
from query_pair_receipt import ORDER, parse_trace, summarize, validate_overlap
from instrument_query_pair import replace_once


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        self.lines = ["MUSIC_QUERY_TEST " + text for text in (
            "requested 4", "start 4", "vm", "requested 5", "stale", "finish 4",
            "start 5", "finish 5", "rendered 5")]
        self.events = parse_trace(self.lines)

    def test_active_query(self):
        validate_overlap(self.events, 4, 5)
        # Legitimate inter-thread race at the generation atomic store.
        events = self.events[:3] + [self.events[4], self.events[3]] + self.events[5:]
        validate_overlap(events, 4, 5)

    def test_cached_or_completed_is_not_overlap(self):
        for missing in ("vm", "stale", "finish"):
            with self.subTest(missing=missing), self.assertRaises(ValueError):
                validate_overlap([event for event in self.events if event != (missing, 4)], 4, 5)

    def test_latest_worker_must_actually_finish(self):
        for absent in (("start", 5), ("finish", 5), ("rendered", 5)):
            with self.subTest(absent=absent), self.assertRaises(ValueError):
                validate_overlap([e for e in self.events if e != absent], 4, 5)

    def test_old_render_never_allowed(self):
        for index in (3, 6):
            with self.subTest(index=index), self.assertRaises(ValueError):
                validate_overlap(self.events[:index] + [("rendered", 4)] + self.events[index:], 4, 5)

    def test_bad_worker_records(self):
        for records in (["vm"], ["start 1", "finish 2"], ["start 1", "start 2"], ["oops"]):
            with self.subTest(records=records), self.assertRaises(ValueError):
                parse_trace(["MUSIC_QUERY_TEST " + line for line in records])

    def test_full_abba(self):
        receipts = [dict(variant=v, tracks=100000, queue_exact=True, catalog_exact=True,
                         catalog_sha256="a"*64, normal_rows=50, latest_rows=1,
                         initial_queue_id=1, added_queue_id=2,
                         broad=4, latest=5, events=self.events, normal_ms=10, superseded_ms=20)
                    for v in ORDER]
        self.assertEqual(summarize(receipts)["candidate"]["normal_ms"]["samples"], 6)
        for mutate in (lambda r: r.pop(), lambda r: r[0].update(queue_exact=False),
                       lambda r: r[0].update(superseded_ms=float("nan")),
                       lambda r: r[0].update(variant="candidate"),
                       lambda r: r[0].update(catalog_sha256="b"*64),
                       lambda r: r[0].update(added_queue_id=1),
                       lambda r: r[0].update(normal_rows=49)):
            bad = copy.deepcopy(receipts)
            mutate(bad)
            with self.assertRaises(ValueError):
                summarize(bad)

    def test_exact_anchor(self):
        for source in ("", "foo foo"):
            with self.assertRaises(ValueError):
                replace_once(source, "foo", "bar")
        self.assertEqual(replace_once("foo", "foo", "bar"), "bar")


if __name__ == "__main__":
    unittest.main()
