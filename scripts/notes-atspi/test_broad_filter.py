"""Independent contracts for the paired broad-query GUI measurement."""
import json
import tempfile
import unittest
from enum import Enum
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import probe
from summarize_empty_filter import BROAD_KEYS, BROAD_SUCCESS, ORDER, summarize


def metric(**overrides):
    return dict(dict(matches=2047, observed=2048, reused=2048,
                     read_files=0, fts_used=True, fallback=None), **overrides)


def append_metric(path, **overrides):
    with path.open("ab") as stream:
        stream.write(b"JWM_NOTES_SEARCH " + json.dumps(metric(**overrides)).encode() + b"\n")


class BroadFixtureTests(unittest.TestCase):
    def test_fixture_matches_full_query_and_prefix_control(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True)
            entries = sorted(root.glob("*.txt"), key=lambda f: (-f.stat().st_mtime_ns, f.name))
            self.assertEqual(len(entries), 2048)
            self.assertEqual([f.name for f in entries[:5]],
                             ["a.txt", "decoy.txt", "z.txt", "bulk-0000.txt", "bulk-0001.txt"])
            full, prefix, narrow = [], [], []
            for entry in entries:
                body = entry.read_text().lower()
                if probe.BROAD_FILTER_TERM in body:
                    full.append(entry.name)
                if probe.BROAD_FILTER_TERM[:-1] in body:
                    prefix.append(entry.name)
                if probe.EMPTY_FILTER_TERM in body:
                    narrow.append(entry.name)
            self.assertEqual(narrow, ["a.txt"])
            self.assertEqual(len(prefix), 2048)
            self.assertEqual(full, [f.name for f in entries if f.name != "decoy.txt"])
            self.assertGreater(entries[0].stat().st_size, 64 * 1024)

    def test_case_free_fixture_has_four_exact_late_hits_and_2044_misses(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, case_free=True)
            original = {p.name: p.read_bytes() for p in root.glob("*.txt")}
            probe.verify_case_free_fixture(original)
            self.assertEqual({name for name, body in original.items()
                              if probe.CASE_FREE_TERM in body.decode().lower()},
                             probe.CASE_FREE_POSITIVES)
            self.assertTrue(all(b"!" in body for body in original.values()))
            original["decoy.txt"] += b"!7"
            with self.assertRaisesRegex(probe.ProbeError, "case-free-fixture"):
                probe.verify_case_free_fixture(original)

    def test_casefold_fixture_has_no_lowercase_literal_and_keeps_exact_matches(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, casefold=True)
            files = list(root.glob("*.txt"))
            self.assertEqual(len(files), 2048)
            term = probe.BROAD_FILTER_TERM
            for path in files:
                raw = path.read_bytes()
                self.assertNotIn(term.encode("ascii"), raw)
                self.assertEqual(term in raw.decode("utf8").lower(), path.name != "decoy.txt")
                self.assertIn(term[:-1], raw.decode("utf8").lower())
                if path.name != "decoy.txt":
                    self.assertIn(term.upper().encode("ascii"), raw[:256])
                    self.assertFalse(raw[:256].isascii())
                    self.assertGreaterEqual(len(raw), 1024)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, casefold=True)

    def test_tagged_fixture_uses_two_real_spellings_and_code_only_decoy(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, tagged=True)
            entries = sorted(root.glob("*.txt"), key=lambda f: (-f.stat().st_mtime_ns, f.name))
            self.assertEqual(len(entries), 2048)
            self.assertEqual([f.name for f in entries[:5]],
                             ["a.txt", "decoy.txt", "z.txt", "bulk-0000.txt", "bulk-0001.txt"])
            term = probe.BROAD_FILTER_TERM
            comments, inline = [], []
            for entry in entries:
                body = entry.read_text()
                self.assertGreater(entry.stat().st_size, 64 * 1024)
                if entry.name == "decoy.txt":
                    self.assertTrue(body.endswith(
                        f"<!-- jwm-tags: {term[:-1]}y -->\n"
                        f"```markdown\n<!-- jwm-tags: {term} -->\n"
                        f"#{term}\n```\n`#{term}`\n"))
                    continue
                if body.endswith(f"<!-- jwm-tags: {term.upper()} -->\n"):
                    comments.append(entry.name)
                    self.assertNotIn(f"#{term}", body)
                else:
                    self.assertTrue(body.endswith(f"正文 #{term}\n"))
                    inline.append(entry.name)
                    self.assertNotIn("<!-- jwm-tags:", body)
            self.assertEqual((len(comments), len(inline)), (1024, 1023))
            self.assertIn("a.txt", comments)
            self.assertIn("z.txt", inline)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, tagged=True)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, broad=True, casefold=True, tagged=True)

    def test_code_dense_tagged_fixture_has_exact_body_and_decoy(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, tagged=True, code_dense=True)
            original = {p.name: p.read_bytes() for p in root.glob("*.txt")}
            probe.verify_code_dense_fixture(original)
            marker = probe.BROAD_FILTER_TERM
            self.assertTrue(original["decoy.txt"].endswith(
                f"`#{marker}`\n".encode("utf8")))
            self.assertTrue(original["a.txt"].endswith(
                f"<!-- jwm-tags: {marker.upper()} -->\n".encode("utf8")))
            self.assertTrue(original["z.txt"].endswith(
                f"正文 #{marker}\n".encode("utf8")))
            original["a.txt"] = original["a.txt"].replace(
                probe.CODE_DENSE_LINE.encode("utf8"), b"x\n", 1)
            with self.assertRaisesRegex(probe.ProbeError, "code-dense-fixture"):
                probe.verify_code_dense_fixture(original)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, broad=True, code_dense=True)

    def test_short_fixture_late_mixed_case_and_prefix_only_decoy(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, short=True)
            files = list(root.glob("*.txt"))
            self.assertEqual(len(files), 2048)
            for path in files:
                raw = path.read_bytes()
                self.assertNotIn(b"xy", raw)
                self.assertFalse(raw[:256].isascii())
                self.assertNotIn(b"XY", raw[:256])
                self.assertEqual("xy" in raw.decode("utf8").lower(), path.name != "decoy.txt")
                if path.name != "decoy.txt":
                    self.assertTrue(raw.endswith(b"XY\n"))
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, short=True)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, broad=True, short=True, casefold=True)

    def test_special_fold_fixture_requires_cross_mapping_and_rejects_reverse(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, short=True, special_fold=True)
            original = {p.name: p.read_bytes() for p in root.glob("*.txt")}
            probe.verify_special_fold_fixture(original)
            original["decoy.txt"] += "Kİ".encode()
            with self.assertRaises(probe.ProbeError):
                probe.verify_special_fold_fixture(original)

    def test_ascii_prefix_fixture_requires_mixed_body_within_admission_sample(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True, short=True, special_fold=True,
                                           ascii_prefix=True)
            original = {p.name: p.read_bytes() for p in root.glob("*.txt")}
            probe.verify_special_fold_fixture(original, ascii_prefix=True)
            with self.assertRaises(probe.ProbeError):
                probe.verify_special_fold_fixture(original)
            original["decoy.txt"] = b"A" * 1024 + original["decoy.txt"]
            with self.assertRaises(probe.ProbeError):
                probe.verify_special_fold_fixture(original, ascii_prefix=True)
            with self.assertRaises(ValueError):
                probe.write_long_notes_fixture(root, broad=True, ascii_prefix=True)

    def test_metadata_touch_preserves_bytes_identity_and_order(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_long_notes_fixture(root, broad=True)
            paths = sorted(root.glob("*.txt"))
            before = {p: (p.stat().st_mtime_ns, p.stat().st_ino, p.read_bytes()) for p in paths}
            probe.touch_bulk_metadata(root)
            changed = [p for p in paths if p.stat().st_mtime_ns != before[p][0]]
            self.assertEqual(len(changed), 128)
            self.assertTrue(all(p.name.startswith("bulk-") for p in changed))
            self.assertEqual(sorted(paths, key=lambda p: (-before[p][0], p.name)),
                             sorted(paths, key=lambda p: (-p.stat().st_mtime_ns, p.name)))
            self.assertTrue(all(p.stat().st_ino == before[p][1] and p.read_bytes() == before[p][2] for p in paths))

    def test_metadata_witness_requires_exact_reread_count(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            path.touch()
            append_metric(path)
            append_metric(path, read_files=127, reused=1921)
            append_metric(path, read_files=128, reused=1920, matches=2048)
            self.assertFalse(probe.broad_search_witness(path, 0, metadata=True))
            offset = path.stat().st_size
            append_metric(path, read_files=128, reused=1920)
            self.assertTrue(probe.broad_search_witness(path, offset, metadata=True))
            self.assertFalse(probe.broad_search_witness(path, offset))
    def test_short_warm_index_requires_non_fts_and_exact_count(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            path.touch()
            append_metric(path)
            append_metric(path, fts_used=False, matches=2048)
            self.assertFalse(probe.broad_search_witness(path, 0, short=True))
            append_metric(path, fts_used=False)
            self.assertTrue(probe.broad_search_witness(path, 0, short=True))

    def test_tagged_witness_rejects_fts_and_wrong_counts(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            path.touch()
            append_metric(path, fts_used=False)
            offset = path.stat().st_size
            append_metric(path)
            append_metric(path, fts_used=False, matches=2048)
            append_metric(path, fts_used=False, reused=2047)
            self.assertFalse(probe.broad_search_witness(path, offset, tagged=True))
            append_metric(path, fts_used=False)
            self.assertTrue(probe.broad_search_witness(path, offset, tagged=True))
            self.assertTrue(probe.broad_search_witness(path, offset))
            self.assertFalse(probe.broad_search_witness(path, path.stat().st_size, tagged=True))

    def test_witness_requires_fresh_full_warm_index(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace"
            path.touch()
            append_metric(path)
            offset = path.stat().st_size
            for changes in (dict(matches=2048), dict(reused=2047), dict(observed=2047),
                            dict(read_files=1), dict(fts_used=False), dict(fallback="failed")):
                append_metric(path, **changes)
            record = metric()
            del record["fallback"]
            with path.open("ab") as stream:
                stream.write(b"JWM_NOTES_SEARCH " + json.dumps(record).encode() + b"\n")
            self.assertFalse(probe.broad_search_witness(path, offset))
            append_metric(path)
            self.assertTrue(probe.broad_search_witness(path, offset))


class BroadSummaryTests(unittest.TestCase):
    def fixture(self):
        return [dict(variant=v, outcome=BROAD_SUCCESS, backend="x11", notes=2048,
                     warm_index=True, expected_matches=2047, prefix_decoy_excluded=True,
                     samples=[dict(zip(BROAD_KEYS, (1.+i, 2.+i, 3.+i)), verified_matches=2047)
                              for i in range(3)]) for v in ORDER]

    def test_metadata_receipts_require_exact_refresh_witness(self):
        receipts = self.fixture()
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, metadata=True)
        for receipt in receipts:
            receipt.update(metadata_fixture=True, metadata_touched=128)
            for sample in receipt["samples"]:
                sample["metadata_touched"] = 128
        self.assertTrue(summarize(receipts, "a"*40, "b"*40, broad=True, metadata=True)["metadata_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True)
        receipts[0]["samples"][0]["metadata_touched"] = 127
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, metadata=True)

    def test_case_free_receipts_require_sparse_count_and_literal_witness(self):
        receipts = self.fixture()
        for receipt in receipts:
            receipt.update(case_free_fixture=True, case_free_misses=2044,
                           late_literal_witness=True, expected_matches=4)
            for sample in receipt["samples"]:
                sample["verified_matches"] = 4
        self.assertTrue(summarize(receipts, "a"*40, "b"*40, broad=True,
                                  case_free=True)["case_free_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True)
        receipts[-1]["samples"][0]["verified_matches"] = 2047
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, case_free=True)

    def test_casefold_receipts_cannot_mix_with_lowercase_controls(self):
        receipts = self.fixture()
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, casefold=True)
        for receipt in receipts:
            receipt["casefold_fixture"] = True
        self.assertTrue(summarize(receipts, "a"*40, "b"*40, broad=True, casefold=True)["casefold_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True)
        receipts[-1]["casefold_fixture"] = False
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, casefold=True)

    def test_tagged_receipts_cannot_mix_with_literal_or_casefold_controls(self):
        receipts = self.fixture()
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, tagged=True)
        for receipt in receipts:
            receipt.update(tagged_fixture=True, code_decoy_excluded=True)
        self.assertTrue(summarize(receipts, "a"*40, "b"*40, broad=True, tagged=True)["tagged_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True)
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, tagged=True, casefold=True)
        receipts[-1]["code_decoy_excluded"] = False
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, tagged=True)

    def test_code_dense_receipts_require_all_actual_body_witnesses(self):
        receipts = self.fixture()
        for receipt in receipts:
            receipt.update(tagged_fixture=True, code_decoy_excluded=True,
                           code_dense_fixture=True, code_dense_rows=1024)
        result = summarize(receipts, "a"*40, "b"*40, broad=True,
                           tagged=True, code_dense=True)
        self.assertTrue(result["code_dense_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, tagged=True)
        receipts[-1]["code_dense_rows"] = 1023
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True,
                      tagged=True, code_dense=True)

    def test_short_receipt_requires_late_casefold_witness(self):
        receipts = self.fixture()
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, short=True)
        for receipt in receipts:
            receipt.update(short_fixture=True, late_casefold_witness=True)
        self.assertTrue(summarize(receipts,"a"*40,"b"*40,broad=True,short=True)["short_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts,"a"*40,"b"*40,broad=True)
        receipts[0]["late_casefold_witness"]=False
        with self.assertRaises(ValueError):
            summarize(receipts,"a"*40,"b"*40,broad=True,short=True)

    def test_special_fold_receipts_are_not_ordinary_short_results(self):
        receipts = self.fixture()
        for receipt in receipts:
            receipt.update(short_fixture=True, late_casefold_witness=True,
                           special_fold_fixture=True, cross_mapping_witness=True)
        self.assertTrue(summarize(receipts, "a"*40, "b"*40, broad=True,
                                  short=True, special_fold=True)["special_fold_fixture"])
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, short=True)
        receipts[0]["cross_mapping_witness"] = False
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, short=True, special_fold=True)

    def test_ascii_prefix_receipts_require_admission_witness(self):
        receipts = self.fixture()
        for receipt in receipts:
            receipt.update(short_fixture=True, late_casefold_witness=True,
                           special_fold_fixture=True, cross_mapping_witness=True,
                           ascii_prefix_fixture=True, admission_boundary_witness=True)
        args = (receipts, "a"*40, "b"*40)
        self.assertTrue(summarize(*args, broad=True, short=True, special_fold=True,
                                  ascii_prefix=True)["ascii_prefix_fixture"])
        with self.assertRaises(ValueError):
            summarize(*args, broad=True, short=True, special_fold=True)
        receipts[0]["admission_boundary_witness"] = False
        with self.assertRaises(ValueError):
            summarize(*args, broad=True, short=True, special_fold=True, ascii_prefix=True)

    def test_strict_abba(self):
        result = summarize(self.fixture(), "a"*40, "b"*40, broad=True)
        self.assertEqual(result["metrics_ms"][BROAD_KEYS[0]]["candidate"],
                         dict(count=6, p50=2., p95_nearest_rank=3.))
        for key, value in (("prefix_decoy_excluded", False), ("expected_matches", 2048),
                           ("variant", "candidate"), ("warm_index", False)):
            receipts = self.fixture()
            receipts[0][key] = value
            with self.assertRaises(ValueError):
                summarize(receipts, "a"*40, "b"*40, broad=True)
        receipts = self.fixture()
        receipts[0]["samples"][0]["verified_matches"] = 2048
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True)
        with self.assertRaises(ValueError):
            summarize(self.fixture(), "a"*40, "b"*40)


class BroadProbeTests(unittest.TestCase):
    def exercise(self, invalid=None, tagged=False, short=False, case_free=False):
        role = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL STATIC DIALOG")
        state_type = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=role, StateType=state_type, CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "data" / "jwm" / "notes"
            root.mkdir(parents=True)
            source, target = root / "a.txt", root / "z.txt"
            source.write_text(probe.INITIAL + "\n" + probe.EMPTY_FILTER_TERM + "\n")
            target.write_text(probe.TARGET + "\nunique broad target\n")
            trace = root.parent / "trace"
            trace.touch()
            original_inode = source.stat().st_ino
            state = dict(query="empty", focus=probe.EDITOR, title=probe.INITIAL,
                         clipboard=b"", copies=0, observations=0, transitions=0)

            class Node:
                def __init__(self, name, kind, children=(), position=0, action=None):
                    self.name, self.kind, self.children = name, kind, list(children)
                    self.position, self.action = position, action
                def clear_cache(self): pass
                def get_child_count(self): return len(self.children)
                def get_child_at_index(self, index): return self.children[index]
                def get_role(self): return self.kind
                def get_name(self): return self.name
                def get_state_set(self):
                    return SimpleNamespace(contains=lambda v: v == state_type.SHOWING or self.name == state["focus"])
                def get_action_iface(self): return self if self.action else None
                def get_n_actions(self): return 1
                def get_action_name(self, _): return "click"
                def do_action(self, _): return self.action()
                def get_component_iface(self):
                    return SimpleNamespace(get_extents=lambda _: SimpleNamespace(width=220, height=40, y=self.position))

            def select(title):
                if title == probe.INITIAL and source.stat().st_ino != original_inode:
                    return False
                if title == probe.TARGET:
                    self.assertGreaterEqual(state["observations"], 4)
                state.update(title=title, focus=probe.EDITOR)
                return True

            def current():
                initial, target_name = probe.INITIAL, probe.TARGET
                decoy = probe.BROAD_DECOY
                names = [initial, decoy, target_name, probe.EMPTY_BULK_FIRST, probe.EMPTY_BULK_SECOND]
                phase = False
                if state["query"] == "narrow":
                    names = [initial]
                elif state["query"] == "broad":
                    state["observations"] += 1
                    # Simulate a partial result, then a provisional result, then final.
                    if state["observations"] == 1 or invalid == "decoy":
                        pass
                    elif state["observations"] in (2, 3):
                        names = [n for n in names if n != decoy]
                        phase = True
                    else:
                        names = [n for n in names if n != decoy]
                nodes = [Node(probe.SEARCH, role.ENTRY), Node(probe.EDITOR, role.DOCUMENT_TEXT)]
                if phase:
                    nodes.append(Node("预览 · 正在核对…", role.LABEL))
                for pos, name in enumerate(names):
                    nodes.append(Node(name, role.PUSH_BUTTON, position=pos*40,
                                      action=lambda name=name: select(name)))
                return Node("root", role.LABEL, nodes)

            def send(*args):
                if args == ("key", "ctrl+f"):
                    state["focus"] = probe.SEARCH
                elif args == ("key", "ctrl+a", "BackSpace"):
                    state["query"] = "empty"
                elif args == ("type", "--", probe.EMPTY_FILTER_TERM):
                    state["query"] = "narrow"
                elif args == ("key", "ctrl+a"):
                    self.assertEqual(state["focus"], probe.SEARCH)
                elif args == ("type", "--delay", "0", "--",
                              probe.CASE_FREE_TERM if case_free else "tag:" + probe.BROAD_FILTER_TERM if tagged else probe.SHORT_FILTER_TERM if short else probe.BROAD_FILTER_TERM):
                    state.update(query="broad", observations=0)
                    state["transitions"] += 1
                    append_metric(trace, matches=2048 if invalid == "count" else 4 if case_free else 2047,
                                  fts_used=(not tagged and not short and not case_free or invalid == "fts"))
                elif args == ("key", "ctrl+a", "ctrl+c"):
                    state["clipboard"] = (source if state["title"] == probe.INITIAL else target).read_bytes()
                    state["copies"] += 1
                elif args != ("key", "Right"):
                    self.fail(f"Unexpected input: {args}")

            samples = []
            if invalid == "decoy":
                # Advance simulated monotonic time without waiting 15 seconds.
                ticks = iter(range(1000))
                with patch.object(probe.time, "monotonic", side_effect=lambda: next(ticks)), \
                        patch.object(probe.time, "sleep"):
                    with self.assertRaisesRegex(probe.ProbeError, "final-actionable"):
                        probe.empty_filter_benchmark(atspi, current, lambda t: state["title"] == t,
                            send, RuntimeError, root, samples, lambda: state["clipboard"], broad=True, trace=trace, tagged=tagged, short=short, case_free=case_free)
            elif invalid in ("count", "fts"):
                with self.assertRaisesRegex(probe.ProbeError, "warm-full-index-count"):
                    probe.empty_filter_benchmark(atspi, current, lambda t: state["title"] == t,
                        send, RuntimeError, root, samples, lambda: state["clipboard"], broad=True, trace=trace, tagged=tagged, short=short, case_free=case_free)
            else:
                outcome = probe.empty_filter_benchmark(atspi, current, lambda t: state["title"] == t,
                        send, RuntimeError, root, samples, lambda: state["clipboard"], broad=True, trace=trace, tagged=tagged, short=short, case_free=case_free)
                self.assertEqual(outcome, BROAD_SUCCESS)
                self.assertEqual(len(samples), 3)
                self.assertTrue(all(s["verified_matches"] == (4 if case_free else 2047) for s in samples))
                self.assertEqual(state["transitions"], 4)
                self.assertEqual(state["title"], probe.TARGET)
                self.assertNotEqual(source.stat().st_ino, original_inode)
            if invalid:
                self.assertEqual(samples, [])

    def test_rejects_partial_and_provisional_before_valid_output(self):
        self.exercise()

    def test_short_probe_preserves_decoy_order_and_version_gates(self):
        self.exercise(short=True)
        self.exercise("decoy", short=True)
        self.exercise("count", short=True)
        self.exercise("fts", short=True)

    def test_case_free_probe_preserves_exact_count_order_and_version_gates(self):
        self.exercise(case_free=True)
        self.exercise("decoy", case_free=True)
        self.exercise("count", case_free=True)
        self.exercise("fts", case_free=True)

    def test_tagged_probe_preserves_decoy_order_and_version_gates(self):
        self.exercise(tagged=True)
        self.exercise("decoy", tagged=True)
        self.exercise("count", tagged=True)
        self.exercise("fts", tagged=True)

    def test_rejects_decoy_and_wrong_full_count(self):
        self.exercise("decoy")
        self.exercise("count")
