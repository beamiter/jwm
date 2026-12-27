import copy
import json
import tempfile
import subprocess
from pathlib import Path
import unittest

from music_render_probe import PIN, instrument_source, instrument_driver, timings, search_timings, summarize, validate

HERE = Path(__file__).parent


class ProbeTests(unittest.TestCase):
    def test_exact_production_anchors(self):
        # This diagnostic is explicitly pinned, not a test of future product
        # source. The workflow fetches the exact commit before verification.
        source = [subprocess.check_output(
            ["git", "-C", str(HERE), "show", f"{PIN}:crates/jwm_music/{path}"], text=True
        ) for path in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
        manifest, lib, app = instrument_source(*source)
        self.assertEqual(manifest, source[0])
        self.assertIn("let render_started = Instant::now();", app)
        self.assertIn("let render_us = render_started.elapsed().as_micros();", app)
        self.assertEqual(app.count("MUSIC_RENDER_TEST"), 1)
        self.assertIn("list.set_sensitive(true);", app)
        self.assertIn("if latest.load(Ordering::Acquire) != id", app)
        self.assertIn("let obsolete = !active();", lib)
        self.assertIn("obsolete\n", lib)
        with self.assertRaises(ValueError):
            instrument_source(source[0], source[1], source[2].replace("list.set_sensitive(true);", ""))
        driver = instrument_driver((HERE / "gtk-query-pair.py").read_text())
        compile(driver, "generated-driver", "exec")
        self.assertIn('wait(lambda: ("rendered", repeat_generation) in records())', driver)
        self.assertIn("validate_overlap(events, broad, latest)", driver)
        self.assertIn("assert added() and catalog_digest(database)", driver)

    def fixture(self):
        events = [("requested", 1), ("start", 1), ("finish", 1), ("rendered", 1),
                  ("requested", 2), ("start", 2), ("finish", 2), ("rendered", 2),
                  ("requested", 3), ("start", 3), ("finish", 3), ("rendered", 3),
                  ("requested", 4), ("start", 4), ("finish", 4), ("rendered", 4),
                  ("requested", 5), ("start", 5), ("vm", 5), ("requested", 6),
                  ("stale", 5), ("finish", 5), ("start", 6), ("finish", 6), ("rendered", 6)]
        r = dict(variant="candidate", tracks=100_000, normal_rows=50, latest_rows=1,
                 queue_exact=True, catalog_exact=True, initial_queue_id=1, added_queue_id=2,
                 events=events, normal_generation=2, repeat_generation=3, broad=5, latest=6,
                 normal_ms=180., repeat_ms=20., superseded_ms=30.)
        lines = ["MUSIC_RENDER_TEST 1 0 1 false 200", "MUSIC_RENDER_TEST 2 1 50 false 2000",
                 "MUSIC_RENDER_TEST 3 50 50 true 1900", "MUSIC_RENDER_TEST 4 50 0 false 200",
                 "MUSIC_RENDER_TEST 6 0 1 false 300"]
        lines.extend(f"MUSIC_RENDER_SEARCH_TEST {i} 500" for i in range(1, 7))
        return r, lines

    def test_exact_binding(self):
        r, lines = self.fixture()
        self.assertEqual(validate(r, lines)["identical"], dict(worker_ms=.5, publish_ms=1.9, actionable_ms=20.))
        for altered in (lines[:-1], lines + [lines[0]], lines + [lines[-1]], lines + ["MUSIC_RENDER_TEST 5 0 50 false 1"],
                        [line.replace("50 50 true", "50 50 false") for line in lines],
                        [line.replace("1900", "21000") for line in lines]):
            with self.subTest(altered=altered), self.assertRaises(ValueError):
                validate(r, altered)
        for key, value in (("queue_exact", False), ("repeat_generation", 2), ("normal_ms", float("nan"))):
            bad = copy.deepcopy(r)
            bad[key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                validate(bad, lines)

    def test_six_unique_receipts_one_catalog(self):
        r, lines = self.fixture()
        r["catalog_sha256"] = "a" * 64
        with tempfile.TemporaryDirectory() as temporary:
            paths = [Path(temporary) / f"receipt-{i}.json" for i in range(6)]
            for path in paths:
                path.write_text(json.dumps(r))
                path.with_suffix(".log").write_text("\n".join(lines))
            self.assertEqual(summarize(paths)["normal"]["worker_ms"]["count"], 6)
            self.assertEqual(summarize(paths)["identical"]["publish_ms"]["p95_nearest_rank_ms"], 1.9)
            with self.assertRaises(ValueError):
                summarize(paths[:-1])
            with self.assertRaises(ValueError):
                summarize(paths[:-1] + paths[:1])
            r["catalog_sha256"] = "b" * 64
            paths[-1].write_text(json.dumps(r))
            with self.assertRaises(ValueError):
                summarize(paths)

    def test_parser_rejects_invalid_trace(self):
        for line in ("MUSIC_RENDER_SEARCH_TEST 1 -1", "MUSIC_RENDER_SEARCH_TEST -1 1"):
            with self.assertRaises(ValueError):
                search_timings([line])
        for line in ("MUSIC_RENDER_TEST 1 1 51 false 1", "MUSIC_RENDER_TEST -1 1 1 true 1",
                     "MUSIC_RENDER_TEST 1 1 1 unknown 1", "MUSIC_RENDER_TEST 1 1 1 true -1"):
            with self.subTest(line=line), self.assertRaises(ValueError):
                timings([line])


if __name__ == "__main__":
    unittest.main()
