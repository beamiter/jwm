"""Synthetic contract tests only. Real timings require the private native runner."""
import copy
import json
from pathlib import Path
import tempfile
import unittest

import music_latency_pair as pair
import test_music_render_probe as probe

HERE = Path(__file__).parent


def fixture(slot=1, mode="default"):
    r, lines = probe.ProbeTests().fixture()
    index = slot + (1000 if mode == "cairo" else 0)
    arm = pair.MATRIX[slot-1]
    r.update(variant=arm, slot=slot, renderer=mode, cursor=None, observations={},
             binary_sha256=("a" if arm=="baseline" else "b")*64, session_id=f"{index:032x}",
             root_sha256="c"*64, catalog_sha256="d"*64,
             revision=pair.BASE if arm=="baseline" else "1"*40)
    lines.append("MUSIC_RENDERER " + ("GskCairoRenderer" if mode=="cairo" else "GskGLRenderer"))
    for kind, gen in r["events"]:
        suffix = "" if kind in ("vm", "stale") else f" {gen}"
        lines.append("MUSIC_QUERY_TEST " + kind + suffix)
        if kind=="rendered":
            lines.append(f"MUSIC_REUSE_TEST {gen} {str(gen==3).lower()}")
    for label, (key, wall) in pair.LABELS.items():
        gen = r[key]
        start = index*1_000_000 + gen*20_000
        r[wall] = 10.
        r["observations"][label] = dict(generation=gen, input=start, observed=start+5000,
                                         first=start+6000, tree=start+8500, full=start+10000,
                                         attempts=1)
        for phase, offset in (("signal", 5), ("change", 10), ("dispatch", 20), ("start", 30), ("finish", 550),
                              ("send", 600), ("notify", 620), ("receive_wake", 700),
                              ("publish", 3000), ("before", 4000), ("after", 7000)):
            lines.append(f"MUSIC_STAGE {gen} {phase} {start+offset}")
    return r, lines


class StageTests(unittest.TestCase):
    def test_both_revisions_use_exact_row_reuse_and_passive_frame_observers(self):
        sources = [(HERE.parent / fn).read_text() for fn in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
        manifest, lib, app = pair.transform_stages(*sources)
        self.assertEqual(sources[0], manifest)
        self.assertIn("let obsolete = !active();", lib)
        for text in ("clock.connect_before_paint", "clock.connect_after_paint(move |_| {",
                     'let reused = refresh_library_rows', 'music_mark(id, "publish")',
                     'music_stamp(id, "dispatch"', "MUSIC_RENDERER {}"):
            self.assertEqual(app.count(text), 1)
        self.assertEqual(app.count(".queue_draw("), sources[2].count(".queue_draw("))
        with self.assertRaises(ValueError):
            pair.transform_stages(*sources[:2], sources[2].replace("wake();", ""))
        driver = pair.driver_source()
        for text in ('"ctrl+Return"', 'assert added() and catalog_digest(database)',
                     'assert root_snapshot() == root_id', 'validate_overlap(events, broad, latest)',
                     'wait(lambda: actionable(expected))', 'for i, title in enumerate(expected)',
                     'env.pop("GSK_RENDERER", None)', 'if app.get_process_id() == process.pid'):
            self.assertIn(text, driver)
        self.assertLess(driver.index("first = now()"), driver.index("wait(lambda: actionable(expected))"))

    def test_parallel_frame_and_accessibility_branches(self):
        r, lines = fixture()
        route, m = pair.validate_trial(r, lines)["normal"]
        self.assertEqual(route, "wake")
        self.assertEqual(m["input_to_publish_ms"], 3)
        self.assertEqual(m["frame_wait_ms"], 1)
        self.assertEqual(m["frame_ms"], 3)
        self.assertEqual(m["input_to_after_paint_ms"], 7)
        self.assertEqual(m["input_to_first_ms"], 6)
        self.assertEqual(m["input_to_verified_ms"], 10)
        self.assertEqual(m["notify_to_wake_drain_ms"], .08)
        poll = [s.replace("receive_wake", "receive_poll") for s in lines]
        source, values = pair.validate_trial(r, poll)["normal"]
        self.assertEqual(source, "poll")
        self.assertNotIn("notify_to_wake_drain_ms", values)
        early = [s.replace("notify 1040620", "notify 1040701") for s in lines]
        self.assertNotIn("notify_to_wake_drain_ms", pair.validate_trial(r, early)["normal"][1])

    def test_no_fabricated_or_stale_intervals(self):
        r, lines = fixture()
        for bad in [lines[:-1], lines+lines[-1:], lines+["MUSIC_STAGE 6 receive_poll 1100"],
                    lines+["MUSIC_STAGE 2 extra 42"], lines+["MUSIC_QUERY_TEST rendered 5"],
                    [s.replace("MUSIC_REUSE_TEST 3 true", "MUSIC_REUSE_TEST 3 false") for s in lines],
                    [s for s in lines if "stale" not in s],
                    [s.replace("2 dispatch", "7 dispatch") for s in lines]]:
            with self.subTest(last=bad[-1]), self.assertRaises(ValueError):
                pair.validate_trial(r, bad)
        for k, v in [("queue_exact", False), ("catalog_exact", False), ("cursor", 1),
                     ("repeat_ms", float("nan")), ("added_queue_id", 1), ("normal_rows", 49)]:
            with self.subTest(k=k), self.assertRaises(ValueError):
                pair.validate_trial({**r, k:v}, lines)
        for k, v in [("generation", 2), ("input", 0), ("first", 1), ("full", 2), ("attempts", 0)]:
            bad = copy.deepcopy(r)
            bad["observations"]["identical"][k] = v
            with self.subTest(k=k), self.assertRaises(ValueError):
                pair.validate_trial(bad, lines)

    def test_one_arm_profile_never_reports_a_speedup(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for mode in ("default", "cairo"):
                for slot in range(1, len(pair.PROFILE)+1):
                    row, logs = fixture(slot, mode)
                    row.update(variant="baseline", binary_sha256="a"*64, revision=pair.BASE)
                    path = root / f"{mode}-{slot}.json"
                    path.write_text(json.dumps(row))
                    path.with_suffix(".log").write_text("\n".join(logs))
            profile = pair.summarize(root, None)
            self.assertEqual(profile["sessions"], 60)
            self.assertNotIn("abba", profile["renderers"]["default"]["normal"])
            with self.assertRaises(ValueError):
                pair.summarize(root, "1"*40)
            for path in root.glob("default-*.log"):
                path.write_text(path.read_text().replace("GskGLRenderer", "GskCairoRenderer"))
            with self.assertRaisesRegex(ValueError, "fell back"):
                pair.summarize(root, None)

    def test_two_complete_matrices_and_replay_refusal(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for mode in ("default", "cairo"):
                for slot in range(1, len(pair.MATRIX)+1):
                    row, logs = fixture(slot, mode)
                    p = root / f"{mode}-{slot}.json"
                    p.write_text(json.dumps(row))
                    p.with_suffix(".log").write_text("\n".join(logs))
            summary = pair.summarize(root, "1"*40)
            self.assertEqual(summary["sessions"],120)
            for result in summary["renderers"].values():
                for name in pair.LABELS:
                    for arm in ("baseline","candidate"):
                        self.assertEqual(result[name][arm]["timing"]["input_to_first_ms"]["count"],30)
            for k,v in (("catalog_sha256","f"*64),("root_sha256","a"*64),
                        ("session_id", f"{1:032x}"), ("binary_sha256","e"*64),
                        ("renderer","default"), ("slot",1), ("revision","7"*40),
                        ("variant","candidate")):
                p.write_text(json.dumps({**row,k:v}))
                with self.subTest(field=k), self.assertRaises(ValueError):
                    pair.summarize(root,"1"*40)
            p.write_text(json.dumps(row))
            p.with_suffix(".log").write_bytes((root / "cairo-1.log").read_bytes())
            with self.assertRaises(ValueError):
                pair.summarize(root,"1"*40)
            p.unlink()
            with self.assertRaises(ValueError):
                pair.summarize(root,"1"*40)

class BoundTests(unittest.TestCase):
    def test_no_row_cache_or_shortened_title_check(self):
        class Node(list):
            name = ""
            def __init__(self, children=(), states=()):
                super().__init__(children)
                self.states = states
                self.reads = 0

            childCount = property(len)

            def getState(self):
                return self

            def contains(self, state):
                return state in self.states

            def __getitem__(self, key):
                self.reads += 1
                return super().__getitem__(key)

        class States:
            STATE_SENSITIVE, STATE_SELECTED, STATE_SHOWING = range(3)

        titles = [f"Title {i}" for i in range(50)]
        listing = Node(states=[0])
        for title in titles:
            label = Node(states=[2])
            label.name = title + chr(10) + "Artist"
            listing.append(Node([label], [1]))
        check = lambda: pair.verify_bound(listing, titles, States)
        self.assertTrue(check())
        self.assertEqual(listing.reads, 50)
        self.assertTrue(all(row.reads == 1 for row in listing))
        for node in (listing, listing[0], listing[0][0]):
            saved = node.states
            node.states = []
            self.assertFalse(check())
            node.states = saved
        listing[-1][0].name = titles[0]
        self.assertFalse(check())
        listing[-1][0].name = titles[-1]
        listing[-1].append(Node())
        self.assertFalse(check())
        listing.pop()
        self.assertFalse(check())

    def test_same_binary_observer_pair_demands_independent_audit(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for mode in ("default","cairo"):
                for slot, arm in enumerate(pair.MATRIX, 1):
                    row, logs = fixture(slot, mode)
                    row.update(experiment="observer", revision=pair.BASE, binary_sha256="a"*64,
                               verifier="bound" if arm == "candidate" else "tree")
                    for obs in row["observations"].values():
                        obs["audit"] = obs["full"] + 1234
                    p = root / f"{mode}-{slot}.json"
                    p.write_text(json.dumps(row))
                    p.with_suffix(".log").write_text(chr(10).join(logs))
            summary = pair.summarize(root,None,observer=True)
            self.assertEqual(summary["mode"], "observer-ABBA")
            self.assertEqual(summary["sessions"],120)
            for k, v in (("revision","9"*40), ("verifier","bound"),
                         ("binary_sha256","b"*64), ("experiment","product")):
                p.write_text(json.dumps({**row, k:v}))
                with self.assertRaises(ValueError):
                    pair.summarize(root,None,observer=True)
            del row["observations"]["normal"]["audit"]
            with self.assertRaises(ValueError):
                pair.validate_trial(row,logs)
