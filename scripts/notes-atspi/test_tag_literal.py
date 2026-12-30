"""Contracts for the distinct tag + case-free literal X11 witness."""
import json
import tempfile
import unittest
from enum import Enum
from pathlib import Path
from types import SimpleNamespace

import probe
from summarize_empty_filter import ORDER, TAG_LITERAL_KEYS, TAG_LITERAL_SUCCESS, summarize


class TaggedLiteralTests(unittest.TestCase):
    def test_exact_fixture_and_ranked_controls(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_tag_literal_fixture(root)
            files = sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)
            self.assertEqual([p.name for p in files[:6]],
                             ["a.txt", "bulk-0002.txt", "decoy.txt", "z.txt",
                              "bulk-0000.txt", "bulk-0001.txt"])
            original = {p.name: p.read_bytes() for p in files}
            probe.verify_tag_literal_fixture(original)
            self.assertEqual({name for name, raw in original.items() if b"!7" in raw},
                             probe.CASE_FREE_POSITIVES | {"decoy.txt"})
            for name, suffix in (("bulk-0002.txt", b"!7"), ("decoy.txt", b" #jwmbroadliteralz"),
                                 ("z.txt", b"!8")):
                corrupted = dict(original)
                corrupted[name] += suffix
                with self.assertRaises(probe.ProbeError):
                    probe.verify_tag_literal_fixture(corrupted)

    def receipts(self):
        return [dict(variant=v, outcome=TAG_LITERAL_SUCCESS, backend="x11", notes=2048,
                     warm_index=True, tag_literal_fixture=True,
                     hit_query=probe.TAG_LITERAL_QUERY, miss_query=probe.TAG_LITERAL_MISS,
                     tag_only_query=probe.TAG_ONLY_QUERY, tag_only_verified_matches=2047,
                     code_decoy_excluded=True, literal_decoy_excluded=True,
                     late_literal_witness=True,
                     samples=[dict(zip(TAG_LITERAL_KEYS, (8., 3., 6., 2., 4.)),
                                   hit_verified_matches=4, miss_verified_matches=0)
                              for _ in range(3)]) for v in ORDER]

    def test_summary_rejects_other_modes_missing_witness_and_wrong_count(self):
        result = summarize(self.receipts(), "a"*40, "b"*40,
                           broad=True, tag_literal=True)
        self.assertEqual(result["metrics_ms"]["hit_outside_worker_ms"]["candidate"]["p50"], 5.)
        self.assertEqual(result["metrics_ms"]["miss_outside_worker_ms"]["candidate"]["p50"], 4.)
        for field, bad in (("hit_query", "!7"), ("tag_only_verified_matches", 2048),
                           ("code_decoy_excluded", False), ("literal_decoy_excluded", False),
                           ("late_literal_witness", False)):
            receipts = self.receipts()
            receipts[0][field] = bad
            with self.assertRaises(ValueError):
                summarize(receipts, "a"*40, "b"*40, broad=True, tag_literal=True)
        for field, bad in (("hit_verified_matches",5), ("miss_verified_matches",1), ("miss_verified_matches",False),
                           ("miss_worker_ms",7.), ("hit_worker_ms",float("nan"))):
            receipts = self.receipts()
            receipts[0]["samples"][0][field] = bad
            with self.assertRaises(ValueError):
                summarize(receipts, "a"*40, "b"*40, broad=True, tag_literal=True)
        for mode in (dict(broad=True, case_free=True), dict(broad=True, tagged=True),
                     dict(broad=True, tagged=True, tag_literal=True)):
            with self.assertRaises(ValueError):
                summarize(self.receipts(), "a"*40, "b"*40, **mode)

    def test_tag_letter_fixture_and_receipt_witnesses(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            probe.write_tag_literal_fixture(root, letter=True)
            original = {p.name:p.read_bytes() for p in root.glob("*.txt")}
            probe.verify_tag_literal_fixture(original, letter=True)
            self.assertEqual({name for name,raw in original.items() if "v" in raw.decode("utf8").lower()},
                             probe.CASE_FREE_POSITIVES | {"decoy.txt"})
            self.assertEqual({name for name,raw in original.items() if "x" in raw.decode("utf8").lower()},
                             {"decoy.txt"})
            for name,suffix in (("bulk-0002.txt",b"v"),("z.txt",b"x"),("decoy.txt",b" #jwmbroadliteralz")):
                corrupted=dict(original);corrupted[name]+=suffix
                with self.assertRaises(probe.ProbeError):
                    probe.verify_tag_literal_fixture(corrupted,letter=True)
        receipts=self.receipts()
        for r in receipts:
            r.update(outcome=probe.TAG_LETTER_SUCCESS,tag_letter_fixture=True,
                     hit_query=probe.TAG_LETTER_QUERY,miss_query=probe.TAG_LETTER_MISS,
                     ascii_uppercase_hit_witness=True,fullwidth_letter_negative=True,
                     miss_only_on_code_decoy=True)
        result=summarize(receipts,"a"*40,"b"*40,broad=True,tag_literal=True,tag_letter=True)
        self.assertTrue(result["tag_letter_fixture"])
        self.assertEqual(result["hit_query"],probe.TAG_LETTER_QUERY)
        with self.assertRaises(ValueError):
            summarize(receipts,"a"*40,"b"*40,broad=True,tag_literal=True)
        for field in ("ascii_uppercase_hit_witness","fullwidth_letter_negative","miss_only_on_code_decoy"):
            copy=[dict(r) for r in receipts];copy[0][field]=False
            with self.assertRaises(ValueError):
                summarize(copy,"a"*40,"b"*40,broad=True,tag_literal=True,tag_letter=True)
        with self.assertRaises(ValueError):
            summarize(receipts,"a"*40,"b"*40,broad=True,tag_letter=True)

    def test_combined_keyboard_control_and_stale_rejection(self):
        self.combined_keyboard_control_and_stale_rejection(False)

    def test_tag_letter_keyboard_control_and_stale_rejection(self):
        self.combined_keyboard_control_and_stale_rejection(True)

    def combined_keyboard_control_and_stale_rejection(self,letter):
        hit_query=probe.TAG_LETTER_QUERY if letter else probe.TAG_LITERAL_QUERY
        miss_query=probe.TAG_LETTER_MISS if letter else probe.TAG_LITERAL_MISS
        roles = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL STATIC DIALOG PANEL")
        states = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=roles, StateType=states,
                                CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)/"data"/"jwm"/"notes"
            root.mkdir(parents=True)
            source, target = root/"a.txt", root/"z.txt"
            source.write_text("a")
            target.write_text("z")
            inode = source.stat().st_ino
            trace = Path(directory)/"trace"
            trace.touch()
            state = dict(query="", focus=probe.EDITOR, title=probe.INITIAL, clip=b"")
            pasted = []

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
                query = state["query"]
                names = [probe.INITIAL]
                if query in ("",probe.TAG_ONLY_QUERY):
                    names.append(probe.TAG_LITERAL_DECOY)
                if query == "":
                    names.append(probe.BROAD_DECOY)
                if query == miss_query:
                    names = []
                elif query != probe.EMPTY_FILTER_TERM:
                    names += [probe.TARGET,probe.EMPTY_BULK_FIRST,probe.EMPTY_BULK_SECOND]
                result = Node("搜索结果",roles.PANEL,children=[
                    Node(name,roles.PUSH_BUTTON,i*40) for i,name in enumerate(names)])
                return Node("root",roles.LABEL,children=[Node(probe.SEARCH,roles.ENTRY),
                            Node(probe.EDITOR,roles.DOCUMENT_TEXT),result])

            def send(*args):
                if args == ("key","ctrl+f"):
                    state["focus"] = probe.SEARCH
                elif args == ("type","--delay","0","--",probe.EMPTY_FILTER_TERM):
                    state["query"] = probe.EMPTY_FILTER_TERM
                elif args == ("key","ctrl+a","ctrl+v"):
                    state["query"] = state["clip"].decode()
                    pasted.append(state["query"])
                    count = {probe.TAG_ONLY_QUERY:2047,hit_query:4,
                             miss_query:0}[state["query"]]
                    with trace.open("a") as stream:
                        stream.write("JWM_NOTES_SEARCH "+json.dumps(dict(matches=count, observed=2048,
                                     reused=2048,read_files=0,fts_used=False,fallback=None,
                                     elapsed_ms=.000001))+"\n")
                elif args == ("key","ctrl+a","ctrl+c"):
                    state["clip"] = target.read_bytes()
                elif args == ("key","Right"):
                    pass
                else:
                    self.fail(str(args))

            samples=[]
            outcome=probe.empty_filter_benchmark(atspi,current,lambda title:state["title"]==title,
                send,RuntimeError,root,samples,lambda:state["clip"],broad=True,trace=trace,
                set_clipboard=lambda text:state.update(clip=text.encode()),tag_literal=True,tag_letter=letter)
            self.assertEqual(outcome,probe.TAG_LETTER_SUCCESS if letter else TAG_LITERAL_SUCCESS)
            self.assertEqual(pasted,[probe.TAG_ONLY_QUERY,hit_query,
                                     miss_query]*4+[hit_query])
            self.assertEqual(len(samples),3)
            self.assertTrue(all(s["hit_verified_matches"]==4 and s["miss_verified_matches"]==0 for s in samples))
            self.assertNotEqual(source.stat().st_ino,inode)
            self.assertEqual(state["title"],probe.TARGET)


if __name__ == "__main__":
    unittest.main()
