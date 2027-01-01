import tempfile
import unittest
from pathlib import Path

import probe
from test_broad_filter import append_metric
from summarize_empty_filter import BROAD_SUCCESS, ORDER
from summarize_observed_id import summarize_mode


class ObservedId(unittest.TestCase):
    def test_real_nested_fixture_and_exact_metadata_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            nested = probe.add_long_path_fixture(root)
            before = {p.name:(p.read_bytes(),p.stat().st_ino,p.stat().st_mtime_ns)
                      for p in nested.glob("*.md")}
            self.assertEqual(len(nested.relative_to(root).parts),8)
            self.assertEqual(len(before),17952)
            self.assertTrue(all(len(str(p.relative_to(root)).encode())>300
                                for p in nested.glob("*.md")))
            self.assertTrue(all(probe.BROAD_FILTER_TERM.encode() not in row[0]
                                and probe.EMPTY_FILTER_TERM.encode() not in row[0]
                                for row in before.values()))
            probe.touch_long_path_metadata(nested)
            after = {p.name:(p.read_bytes(),p.stat().st_ino,p.stat().st_mtime_ns)
                     for p in nested.glob("*.md")}
            self.assertEqual(before.keys(),after.keys())
            self.assertEqual({name for name in before if before[name]!=after[name]},
                             {f"{i:05}-测试.md" for i in range(8)})
            for name in before:
                self.assertEqual(before[name][:2],after[name][:2])

    def test_witness_never_accepts_old_size_or_wrong_read_count(self):
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory)/"trace"
            append_metric(trace)
            append_metric(trace, observed=20000,reused=20000,read_files=0)
            append_metric(trace, observed=20000,reused=19992,read_files=8)
            append_metric(trace, observed=20000,reused=19992,read_files=8,fallback="error")
            self.assertEqual(len(list(probe.broad_search_records(trace,0,long_paths="warm"))),1)
            self.assertEqual(len(list(probe.broad_search_records(trace,0,long_paths="sparse"))),1)

    def test_summary_strict_receipts(self):
        for mode,touched in (("warm",0),("sparse",8)):
            receipts=[]
            for variant in ORDER:
                sample=dict(verified_matches=2047,broad_to_first_actionable_ms=10,
                            broad_to_final_visible_ms=20,activate_to_focused_editor_ms=5,
                            observed=20000,reused=20000-touched,read_files=touched,worker_ms=8)
                receipts.append(dict(variant=variant,backend="x11",outcome=BROAD_SUCCESS,
                                     notes=20000,warm_index=True,long_paths=mode,
                                     long_path_metadata_touched=touched,expected_matches=2047,
                                     prefix_decoy_excluded=True,samples=[dict(sample) for _ in range(3)]))
            result=summarize_mode(receipts,"a"*40,"b"*40,mode)
            self.assertEqual(result["metrics_ms"]["worker_ms"]["baseline"]["count"],6)
            receipts[0]["samples"][0]["observed"]=2048
            with self.assertRaises(ValueError):
                summarize_mode(receipts,"a"*40,"b"*40,mode)


if __name__ == "__main__":
    unittest.main()
