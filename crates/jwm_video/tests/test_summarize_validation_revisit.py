import unittest
from summarize_validation_revisit import driver, worker, summarize, ORDER

class RevisitSummaryTests(unittest.TestCase):
    def driver_log(self):
        return ("TIMELINE_SOURCE_SHA256 "+"a"*64+"\n"
                "TIMELINE_JITTER_CALIBRATION [(4,5,7),(6,5,7)]\n"
                "TIMELINE_COMPARISON during_motion=1 caption_ms=40 pixels_observed_ms=50\n"
                "TIMELINE_COMPARISON_INPUT count=120 max_gap_ms=20 span_ms=2000\n"
                "TIMELINE_REVISIT caption_ms=12 pixels_observed_ms=23 blue=14400\n"
                "PASS real hover red/blue pixels, no playback/metadata/rate mutation, pinned executable replacement, changed-source suppression, maximum children=1, slots drained, Quit\n")
    def worker_log(self):
        return "THUMBNAIL_CACHE pairs=14 exact_pixels=14 validation_hits=14 raw_ms="+repr([[40.,5.]]*14)+"\ntest result: ok. 1 passed; 0 failed; 4 filtered out\n"
    def sessions(self):
        return [dict(arm=a,driver=driver(self.driver_log()),worker=worker(self.worker_log())) for a in ORDER]
    def test_distinct_matched_exact_receipts(self):
        s=summarize(self.sessions(),"a"*40,"b"*40)
        self.assertEqual(s["metrics_ms"]["revisit_pixels_observed_ms"]["candidate"]["p50"],23.)
        self.assertEqual(s["metrics_ms"]["worker_cached_session_median_ms"]["baseline"]["count"],6)
        prefixed="test exact_revisited_tiles_validate_before_reuse_and_match_fresh_decodes ... "+self.worker_log()
        self.assertEqual(worker(prefixed)["cached_session_p50"],5.)

    def test_no_missing_wrong_or_duplicate_gates(self):
        for old,new in (("blue=14400","blue=9999"),("during_motion=1","during_motion=0"),
                        ("max_gap_ms=20","max_gap_ms=120"),("slots drained, Quit","slots not drained"),
                        ("caption_ms=12","caption_ms=24")):
            with self.assertRaises(ValueError):driver(self.driver_log().replace(old,new))
        with self.assertRaises(ValueError):driver(self.driver_log()+self.driver_log())
        for old,new in (("validation_hits=14","validation_hits=13"),("exact_pixels=14","exact_pixels=13"),("1 passed","0 passed")):
            with self.assertRaises(ValueError):worker(self.worker_log().replace(old,new))
    def test_mismatched_sources_buckets_or_order_rejected(self):
        for key,bad in (("source","b"*64),("points",[(1,2,3),(4,5,3)])):
            s=self.sessions();s[1]["driver"][key]=bad
            with self.assertRaises(ValueError):summarize(s,"a"*40,"b"*40)
        s=self.sessions();s[1]["arm"]="baseline"
        with self.assertRaises(ValueError):summarize(s,"a"*40,"b"*40)
