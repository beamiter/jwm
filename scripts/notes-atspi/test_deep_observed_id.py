import tempfile
import unittest
from pathlib import Path
import hashlib

import probe
from test_broad_filter import append_metric
from summarize_empty_filter import BROAD_SUCCESS
from verify_deep_observed_id import verify, expected_hashes


class DeepObservedId(unittest.TestCase):
    def test_matching_paths_edits_and_exact_source(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            probe.write_long_notes_fixture(root, broad=True)
            nested = probe.add_long_path_fixture(root)
            probe.move_deep_matches(root,nested)
            expected = probe.long_path_snapshot(root,nested)
            self.assertEqual(len(expected),17954)
            self.assertEqual(len(list(root.glob("*.txt"))),2046)
            self.assertEqual({p.name for p,b in expected.items() if probe.BROAD_FILTER_TERM.encode() in b},
                             set(probe.DEEP_MATCH_NAMES))
            target = nested / "z.txt"
            stale = nested / "bulk-0000.txt"
            old_stale = stale.read_bytes()
            before = {p.name:(p.stat().st_ino,p.stat().st_mtime_ns) for p in nested.iterdir()}
            hashes=[]
            for i in range(4):
                probe.change_deep_target(root,nested,expected,i)
                self.assertEqual(probe.long_path_snapshot(root,nested),expected)
                self.assertEqual(stale.read_bytes(),old_stale)
                if i: hashes.append(hashlib.sha256(target.read_bytes()).hexdigest())
            self.assertEqual(hashes,expected_hashes())
            after = {p.name:(p.stat().st_ino,p.stat().st_mtime_ns) for p in nested.iterdir()}
            self.assertEqual({name for name in before if before[name]!=after[name]},
                             {"z.txt", *(f"{i:05}-测试.md" for i in range(7))})
            self.assertEqual(before["z.txt"][0],after["z.txt"][0])

    def test_deep_witness_requires_eight_reads(self):
        with tempfile.TemporaryDirectory() as folder:
            trace=Path(folder)/"trace"
            append_metric(trace,observed=20000,reused=20000,read_files=0)
            append_metric(trace,observed=20000,reused=19992,read_files=8)
            append_metric(trace,observed=20000,reused=19993,read_files=7)
            self.assertEqual(len(list(probe.broad_search_records(trace,0,long_paths="deep"))),1)

    def test_receipt_rejects_stale_versions_wrong_count_and_missing_refusal(self):
        samples=[dict(opened_source_sha256=h,verified_matches=2047,observed=20000,
                      reused=19992,read_files=8,worker_ms=8,
                      broad_to_first_actionable_ms=10,broad_to_final_visible_ms=20,
                      activate_to_focused_editor_ms=5) for h in expected_hashes()]
        receipt=dict(outcome=BROAD_SUCCESS,variant="candidate",backend="x11",notes=20000,
                     gtk_positive_control="action-observed",screen_reader_enabled=True,
                     long_paths="deep",long_path_metadata_touched=7,deep_matching_source_versions=4,
                     deep_stale_replacement_rejected=True,warm_index=True,expected_matches=2047,
                     prefix_decoy_excluded=True,samples=samples)
        self.assertEqual(verify(receipt)["deep_matching_source_versions"],4)
        for key,value in (("deep_stale_replacement_rejected",False),("deep_matching_source_versions",3)):
            with self.assertRaises(ValueError):
                verify(dict(receipt,**{key:value}))
        for key,value in (("opened_source_sha256",samples[1]["opened_source_sha256"]),("read_files",7)):
            changed=[dict(s) for s in samples]
            changed[0][key]=value
            with self.assertRaises(ValueError):
                verify(dict(receipt,samples=changed))


if __name__ == "__main__":
    unittest.main()
