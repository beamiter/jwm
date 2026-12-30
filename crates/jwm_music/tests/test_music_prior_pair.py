"""Source/fixture/receipt contracts; no native GTK claims."""
import copy
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

import music_prior_pair as pair


class PriorPairTests(unittest.TestCase):
    def test_permutation_retains_target_payload_and_actual_sample(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/"db"
            root=Path(d)/"music"
            with sqlite3.connect(path) as db:
                db.executescript("""
                    CREATE TABLE roots(id INTEGER PRIMARY KEY,path TEXT NOT NULL UNIQUE);
                    CREATE TABLE tracks(id INTEGER PRIMARY KEY,root_id INTEGER NOT NULL REFERENCES roots(id),
                        path TEXT NOT NULL UNIQUE,identity TEXT NOT NULL,title TEXT NOT NULL,
                        artist TEXT NOT NULL,album TEXT NOT NULL,duration REAL NOT NULL);
                    CREATE INDEX tracks_by_root ON tracks(root_id);
                    CREATE TABLE queue_items(id INTEGER PRIMARY KEY,track_id INTEGER NOT NULL);
                    CREATE VIRTUAL TABLE search USING fts5(title,artist,album,path,content='tracks',content_rowid='id');
                    CREATE TRIGGER tracks_ai AFTER INSERT ON tracks BEGIN
                    INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END;
                    CREATE TRIGGER tracks_ad AFTER DELETE ON tracks BEGIN
                    INSERT INTO search(search,rowid,title,artist,album,path) VALUES('delete',old.id,old.title,old.artist,old.album,old.path); END;
                """)
                db.execute("INSERT INTO roots VALUES(1,?)",(str(root),))
                db.execute("INSERT INTO tracks VALUES(1,1,?,'target','Pressure Target','','',10)",(str(root/"target.wav"),))
                db.executemany("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(1,?,?,?,'','',.001)",
                               [(str(root/f"track-{i:06}.wav"),f"stamp-{i}",f"Fixture {i}") for i in range(4096)])
            before=pair.payload_digest(path)
            self.assertEqual(pair.admission(path,root),dict(count=64,ascending=63,descending=0,bulk=False))
            pair.permute_catalog(path,4097)
            self.assertEqual(pair.payload_digest(path),before)
            self.assertTrue(pair.admission(path,root)["bulk"])
            with sqlite3.connect(path) as db:
                self.assertEqual(db.execute("SELECT id,path FROM tracks WHERE id=1").fetchone(),(1,str(root/"target.wav")))
                self.assertEqual(db.execute("SELECT count(*) FROM search WHERE search MATCH 'Fixture'").fetchone(),(4096,))
                db.execute("INSERT INTO queue_items VALUES(1,1)")
            with self.assertRaisesRegex(ValueError,"live queue"):
                pair.permute_catalog(path,4097)

    def test_branch_trace_and_summary_fail_closed(self):
        baseline=pair.parse_trace(["JWM_MUSIC_PRIOR_TEST 100000 0 0 0 false 1000000"])[0]
        sorted_trace=pair.parse_trace(["JWM_MUSIC_PRIOR_TEST 100000 64 63 0 false 1000000"])[0]
        random_trace=pair.parse_trace(["JWM_MUSIC_PRIOR_TEST 100000 64 32 31 true 1000000"])[0]
        for bad in ("100000 64 63 1 true 10","100000 63 32 30 true 10","100000 64 32 31 true 0",
                    "100000 64 32 31 maybe 10"):
            with self.assertRaises(ValueError):
                pair.parse_trace([pair.PREFIX+bad])
        with tempfile.TemporaryDirectory() as d:
            def receipts():
                result=[]
                for layout,variant in pair.ORDER:
                    selected = sorted_trace if layout=="sorted" else random_trace
                    sample={k:selected[k] for k in ("count","ascending","descending","bulk")}
                    trace=baseline if variant=="baseline" else selected
                    result.append(dict(layout=layout,variant=variant,tracks=100000,
                        revision=pair.BASELINE if variant=="baseline" else pair.CANDIDATE,
                        outcome="native-noop-queue-checkpoint-exact",catalog_sha256=("a" if layout=="sorted" else "b")*64,
                        payload_sha256="c"*64,sample=copy.deepcopy(sample),trace=copy.deepcopy(trace),
                        stage_ms=1.,scan_ms=2.,actionable_ms=3.,queue_input_ms=4.))
                return result
            paths=[Path(d)/f"{i}.json" for i in range(len(pair.ORDER))]
            def write(rows):
                for p,r in zip(paths,rows):
                    p.write_text(json.dumps(r))
                    t=r["trace"]
                    p.with_suffix(".trace").write_text(pair.PREFIX+
                        f'{t["tracks"]} {t["count"]} {t["ascending"]} {t["descending"]} '
                        f'{str(t["bulk"]).lower()} {round(t["stage_ms"]*1e6)}\n')
            write(receipts())
            summary=pair.summarize(paths)
            self.assertEqual(summary["metrics"]["permuted"]["candidate"]["stage_ms"]["samples_ms"],[1.]*4)
            for field,value in (("revision","wrong"),("outcome","mock"),("catalog_sha256","d"*64),
                                ("stage_ms",0.),("actionable_ms",.25),("payload_sha256","d"*64)):
                rows=receipts();rows[1][field]=value;write(rows)
                with self.assertRaises(ValueError):pair.summarize(paths)
            rows=receipts();rows[9]["trace"]["bulk"]=False;write(rows)
            with self.assertRaises(ValueError):pair.summarize(paths)
            write(receipts())
            with self.assertRaises(ValueError):pair.summarize(paths[:-1]+[paths[0]])
            paths[0].with_suffix(".trace").write_text(pair.PREFIX+"100000 0 0 0 false 999999\n")
            with self.assertRaisesRegex(ValueError,"raw trace"):pair.summarize(paths)

    def test_instrumentation_source_anchors_reject_drift(self):
        with self.assertRaises(ValueError):pair.transform("unknown","baseline")
        with self.assertRaises(ValueError):pair.transform("unknown","candidate")
        with self.assertRaises(ValueError):pair.transform("unknown","other")


if __name__=="__main__":
    unittest.main()
