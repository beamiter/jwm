import json
import tempfile
import unittest
from pathlib import Path

from music_render_pair import ORDER, summarize, transform_candidate, reuse_witnesses, validate_pair
import test_music_render_probe as baseline_fixture


class PairTests(unittest.TestCase):
    def test_candidate_exact_anchors(self):
        root = Path(__file__).parent.parent
        manifest, lib, app = transform_candidate(
            *((root / name).read_text() for name in ("Cargo.toml", "src/lib.rs", "src/app.rs"))
        )
        self.assertIn("let reused = refresh_library_rows", app)
        self.assertIn("MUSIC_REUSE_TEST {id} {reused}", app)
        self.assertIn("let obsolete = !active();", lib)
        self.assertIn("list.set_sensitive(true);", app)

    def test_reuse_must_match_generation(self):
        receipt, lines = baseline_fixture.ProbeTests().fixture()
        markers = ["MUSIC_REUSE_TEST 1 false", "MUSIC_REUSE_TEST 2 false",
                   "MUSIC_REUSE_TEST 3 true", "MUSIC_REUSE_TEST 4 false", "MUSIC_REUSE_TEST 6 false"]
        self.assertEqual(validate_pair(receipt, lines + markers)["identical"]["publish_ms"], 1.9)
        for bad in (markers[:-1], markers + markers[:1],
                    [m.replace("3 true", "3 false") for m in markers],
                    [m.replace("2 false", "2 true") for m in markers]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                validate_pair(receipt, lines + bad)
        receipt["variant"] = "baseline"
        with self.assertRaises(ValueError):
            validate_pair(receipt, lines + markers)
        validate_pair(receipt, lines + [m.replace("3 true", "3 false") for m in markers])

    def test_ordered_twelve_sessions(self):
        receipt, lines = baseline_fixture.ProbeTests().fixture()
        receipt["catalog_sha256"] = "a" * 64
        with tempfile.TemporaryDirectory() as temporary:
            paths = []
            for i, variant in enumerate(ORDER):
                path = Path(temporary) / f"receipt-{i}.json"
                paths.append(path)
                path.write_text(json.dumps({**receipt, "variant": variant}))
                markers = ["MUSIC_REUSE_TEST 1 false", "MUSIC_REUSE_TEST 2 false",
                           f"MUSIC_REUSE_TEST 3 {str(variant == 'candidate').lower()}",
                           "MUSIC_REUSE_TEST 4 false", "MUSIC_REUSE_TEST 6 false"]
                path.with_suffix(".log").write_text("\n".join(lines + markers))
            values = summarize(paths)
            self.assertEqual(values["candidate"]["identical"]["publish_ms"]["count"], 6)
            self.assertEqual(values["baseline"]["normal"]["worker_ms"]["p50_ms"], .5)
            for bad in (paths[:-1], paths[:-1] + paths[:1], [paths[1], paths[0], *paths[2:]]):
                with self.assertRaises(ValueError):
                    summarize(bad)

    def test_parser(self):
        for line in ("MUSIC_REUSE_TEST -1 true", "MUSIC_REUSE_TEST 1 maybe",
                     "MUSIC_REUSE_TEST 1 false extra"):
            with self.subTest(line=line), self.assertRaises(ValueError):
                reuse_witnesses([line])


if __name__ == "__main__":
    unittest.main()
