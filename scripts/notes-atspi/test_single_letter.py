"""Contracts for the exact adjacent one-letter GUI measurement."""
import json
import tempfile
import unittest
from enum import Enum
from pathlib import Path
from types import SimpleNamespace

import probe
from summarize_empty_filter import ORDER, SINGLE_KEYS, SINGLE_SUCCESS, summarize


class SingleLetterTests(unittest.TestCase):
    def test_actual_fixture_order_and_late_witnesses(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            probe.write_single_letter_fixture(root)
            files = sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)
            self.assertEqual([p.name for p in files[:6]],
                             ["a.txt", "decoy.txt", "only.txt", "z.txt",
                              "bulk-0000.txt", "bulk-0001.txt"])
            original = {p.name: p.read_bytes() for p in files}
            probe.verify_single_letter_fixture(original)
            for term, count in (("x", 2047), ("xy", 2046)):
                self.assertEqual(sum(term in raw.decode().lower()
                                     for raw in original.values()), count)
            original["decoy.txt"] += b"x"
            with self.assertRaisesRegex(probe.ProbeError, "late-witness"):
                probe.verify_single_letter_fixture(original)

    def fixture_receipts(self):
        return [dict(variant=v, outcome=SINGLE_SUCCESS, backend="x11", notes=2048,
                     warm_index=True, single_letter_fixture=True, x_query="x", xy_query="xy",
                     x_verified_matches=2047, xy_verified_matches=2046, rapid_xy_verified=True,
                     samples=[dict(zip(SINGLE_KEYS, (4., 2., 3., 1., .5)),
                                   x_verified_matches=2047, xy_verified_matches=2046)
                              for _ in range(3)]) for v in ORDER]

    def test_summary_does_not_conflate_independent_keystrokes(self):
        result = summarize(self.fixture_receipts(), "a"*40, "b"*40,
                           broad=True, single_letter=True)
        self.assertEqual(result["metrics_ms"][SINGLE_KEYS[0]]["candidate"]["p50"], 4.)
        self.assertEqual(result["metrics_ms"][SINGLE_KEYS[1]]["candidate"]["p50"], 2.)
        self.assertEqual(result["samples_per_variant"], 6)
        self.assertEqual(result["metrics_ms"]["x_outside_worker_ms"]["candidate"]["p50"], 3.)
        for invalid in (None, True, -1., float("nan"), 5.):
            receipts = self.fixture_receipts()
            receipts[0]["samples"][0]["x_worker_ms"] = invalid
            with self.assertRaises(ValueError):
                summarize(receipts, "a"*40, "b"*40, broad=True, single_letter=True)
        for field, bad in (("x_query", "xy"), ("rapid_xy_verified", False),
                           ("xy_verified_matches", 2047), ("single_letter_fixture", False)):
            receipts = self.fixture_receipts()
            receipts[0][field] = bad
            with self.assertRaises(ValueError):
                summarize(receipts, "a"*40, "b"*40, broad=True, single_letter=True)
        receipts = self.fixture_receipts()
        receipts[1]["samples"][0]["x_verified_matches"] = 2048
        with self.assertRaises(ValueError):
            summarize(receipts, "a"*40, "b"*40, broad=True, single_letter=True)
        with self.assertRaises(ValueError):
            summarize(self.fixture_receipts(), "a"*40, "b"*40, broad=True, short=True)

    def test_worker_receipt_rejects_duplicate_wrong_count_and_bad_time(self):
        with tempfile.TemporaryDirectory() as d:
            trace = Path(d)/"trace"
            good = dict(matches=2047, observed=2048, reused=2048, read_files=0,
                        fts_used=False, fallback=None, elapsed_ms=3.)
            def write(*records):
                trace.write_text("".join("JWM_NOTES_SEARCH "+json.dumps(r)+"\n" for r in records))
            write(good)
            self.assertEqual(probe.single_letter_worker_ms(trace, 0, 2047, 5.), 3.)
            offset = trace.stat().st_size
            write(good, dict(good, elapsed_ms=4.))
            self.assertEqual(probe.single_letter_worker_ms(trace, offset, 2047, 5.), 4.)
            for records in ((good, good), (dict(good, matches=2046),),
                            (dict(good, elapsed_ms=6.),), (dict(good, elapsed_ms=True),)):
                write(*records)
                with self.assertRaises(probe.ProbeError):
                    probe.single_letter_worker_ms(trace, 0, 2047, 5.)

    def test_keyboard_sequence_and_replacement_negative(self):
        roles = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL STATIC DIALOG")
        states = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=roles, StateType=states, CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)/"data"/"jwm"/"notes"
            root.mkdir(parents=True)
            source, target = root/"a.txt", root/"z.txt"
            source.write_text("a")
            target.write_text("z")
            inode = source.stat().st_ino
            trace = Path(d)/"trace"
            trace.touch()
            state = dict(query="", focus=probe.EDITOR, title=probe.INITIAL, clip=b"")
            typed = []

            def activate(title):
                if title == probe.INITIAL and source.stat().st_ino != inode:
                    return False
                state.update(title=title, focus=probe.EDITOR)
                return True

            class Node:
                def __init__(self, name, role, pos=0, children=()):
                    self.name,self.role,self.pos,self.children=name,role,pos,children
                def clear_cache(self): pass
                def get_child_count(self): return len(self.children)
                def get_child_at_index(self,i): return self.children[i]
                def get_role(self): return self.role
                def get_name(self): return self.name
                def get_state_set(self):
                    return SimpleNamespace(contains=lambda x: x==states.SHOWING or self.name==state["focus"])
                def get_action_iface(self): return self if self.role==roles.PUSH_BUTTON else None
                def get_n_actions(self): return 1
                def get_action_name(self,_): return "click"
                def do_action(self,_): return activate(self.name)
                def get_component_iface(self):
                    return SimpleNamespace(get_extents=lambda _: SimpleNamespace(width=220,height=40,y=self.pos))

            def current():
                names=[probe.INITIAL]
                if state["query"] == probe.EMPTY_FILTER_TERM:
                    return Node("root",roles.LABEL,children=[Node(probe.INITIAL,roles.PUSH_BUTTON),Node(probe.SEARCH,roles.ENTRY)])
                if not state["query"]: names.append(probe.SINGLE_DECOY)
                if state["query"] != "xy": names.append(probe.SINGLE_ONLY)
                names += [probe.TARGET, probe.EMPTY_BULK_FIRST, probe.EMPTY_BULK_SECOND]
                nodes=[Node(probe.SEARCH,roles.ENTRY),Node(probe.EDITOR,roles.DOCUMENT_TEXT)]
                nodes += [Node(name,roles.PUSH_BUTTON,i*40) for i,name in enumerate(names)]
                return Node("root",roles.LABEL,children=nodes)

            def send(*args):
                if args==("key","ctrl+f"): state["focus"]=probe.SEARCH
                elif args==("key","ctrl+a","BackSpace"): state["query"]=""
                elif args[:4]==("type","--delay","0","--"):
                    typed.append(args[-1])
                    state["query"]+=args[-1]
                    count=1 if state["query"]==probe.EMPTY_FILTER_TERM else 2047 if state["query"]=="x" else 2046
                    with trace.open("a") as stream:
                        stream.write("JWM_NOTES_SEARCH "+json.dumps(dict(matches=count, observed=2048,
                                     reused=2048, read_files=0, fts_used=False, fallback=None,
                                     elapsed_ms=.000001))+"\n")
                elif args==("key","ctrl+a","ctrl+c"): state["clip"]=target.read_bytes()
                elif args==("key","Right"): pass
                else: self.fail(str(args))

            samples=[]
            outcome=probe.empty_filter_benchmark(atspi,current,lambda title:state["title"]==title,
                      send,RuntimeError,root,samples,lambda:state["clip"],broad=True,trace=trace,
                      single_letter=True)
            self.assertEqual(outcome,SINGLE_SUCCESS)
            self.assertEqual(typed,[probe.EMPTY_FILTER_TERM]+["x","y"]*4+["xy"])
            self.assertEqual(len(samples),3)
            self.assertEqual(state["title"],probe.TARGET)
            self.assertNotEqual(source.stat().st_ino,inode)


if __name__ == "__main__":
    unittest.main()
