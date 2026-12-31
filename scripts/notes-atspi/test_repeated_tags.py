"""Matched below-cap and sparse control workload contracts."""
import copy
from enum import Enum
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest

import probe
import repeated_tags as repeated
import saturated_tags as shared


class RepeatedTagTests(unittest.TestCase):
    def test_fixture_admission_and_rank_controls(self):
        for control in (False, True):
            with self.subTest(control=control), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                repeated.write_fixture(probe, root, control)
                files = sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)
                self.assertEqual([p.name for p in files],
                                 [repeated.identity(probe, i)[0] for i in range(128)])
                original = {p.name: p.read_bytes() for p in files}
                repeated.verify_fixture(probe, original, control)
                self.assertEqual({q: len(repeated.expected_indices(q)) for q in repeated.COUNTS},
                                 repeated.COUNTS)
                self.assertEqual(sum(b"<!-- jwm-tags: comment -->" in body for body in original.values()), 32)
                self.assertEqual(sum(b"`#hidden`" in body for body in original.values()), 32)
                self.assertEqual(sum(len(body)>=1024 for body in original.values()), 64 if control else 128)
                # Every dense class repeats known finite visible names; this
                # is not the old fixture that hits the 64-distinct cap.
                for i, path in enumerate(files):
                    seed = repeated.SEEDS[i%4].encode("utf8")
                    self.assertEqual(original[path.name].count(seed),
                                     1 if control else repeated.REPEATS[i%4])
                bad = dict(original)
                bad["a.txt"] += b" #unexpected"
                with self.assertRaises(probe.ProbeError):
                    repeated.verify_fixture(probe, bad, control)
                with self.assertRaises(probe.ProbeError):
                    repeated.verify_fixture(probe, original, not control)

    def receipts(self, control=False):
        fixture = repeated.fixture(control)
        return [dict(variant=v, outcome=fixture.SUCCESS, backend="x11", notes=128,
                     gtk_positive_control="action-observed", warm_index=True,
                     **{fixture.FIXTURE_KEY: True}, samples=[{
                        q: dict(matches=n, visible_to_actionable_ms=8., worker_ms=3.)
                        for q, n in fixture.COUNTS.items()} for _ in range(3)])
                for v in shared.ORDER]

    def test_control_and_dense_receipts_cannot_substitute_for_one_another(self):
        for control in (False, True):
            receipts = self.receipts(control)
            result = shared.summarize(receipts, "a"*40, "b"*40, repeated.fixture(control))
            self.assertEqual(result["metrics_ms"]["tag:hidden"]["candidate"]["worker_ms"],
                             dict(count=6, p50=3., p95_nearest_rank=3.))
            with self.assertRaises(ValueError):
                shared.summarize(receipts, "a"*40, "b"*40, repeated.fixture(not control))
            with self.assertRaises(ValueError):
                shared.summarize(receipts, "a"*40, "b"*40)
            for field, bad in (("matches", False), ("matches", 1), ("worker_ms", 9.)):
                corrupt = copy.deepcopy(receipts)
                corrupt[0]["samples"][0]["tag:hidden"][field] = bad
                with self.assertRaises(ValueError):
                    shared.summarize(corrupt, "a"*40, "b"*40, repeated.fixture(control))

    def test_control_flow(self):
        for control in (False, True):
            with self.subTest(control=control):
                self.control_flow(control)

    def control_flow(self, control):
        fixture = repeated.fixture(control)
        roles = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL DIALOG PANEL")
        states = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=roles, StateType=states,
                                CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)/"data"/"jwm"/"notes"
            root.mkdir(parents=True)
            repeated.write_fixture(probe,root,control)
            original={p.name:p.read_bytes() for p in root.glob("*.txt")}
            inode=(root/"a.txt").stat().st_ino
            trace=Path(directory)/"trace"
            trace.touch()
            state=dict(query="",focus=probe.EDITOR,index=0,clip=b"")
            pasted=[]
            opened=[]

            class Node:
                def __init__(self,name,role,index=None,pos=0,children=()):
                    self.name,self.role,self.index,self.pos,self.children=name,role,index,pos,children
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
                def do_action(self,_):
                    if self.index==0 and (root/"a.txt").stat().st_ino!=inode:
                        return False
                    state.update(index=self.index,focus=probe.EDITOR)
                    opened.append(self.index)
                    return True
                def get_component_iface(self):
                    return SimpleNamespace(get_extents=lambda _: SimpleNamespace(width=220,height=40,y=self.pos))

            def current():
                q=state["query"]
                indices=list(range(128)) if not q else [0] if q==probe.EMPTY_FILTER_TERM else fixture.expected_indices(q)
                group=Node("搜索结果",roles.PANEL,children=[
                    Node(fixture.identity(probe,i)[1],roles.PUSH_BUTTON,i,p*40)
                    for p,i in enumerate(indices[:6])])
                return Node("root",roles.LABEL,children=[
                    Node(probe.SEARCH,roles.ENTRY),Node(probe.EDITOR,roles.DOCUMENT_TEXT),group])

            def send(*args):
                if args==("key","ctrl+f"):
                    state["focus"]=probe.SEARCH
                elif args==("type","--delay","0","--",probe.EMPTY_FILTER_TERM):
                    state["query"]=probe.EMPTY_FILTER_TERM
                elif args==("key","ctrl+a","ctrl+v"):
                    q=state["clip"].decode()
                    state["query"]=q
                    pasted.append(q)
                    with trace.open("a") as stream:
                        stream.write("JWM_NOTES_SEARCH "+json.dumps(dict(matches=fixture.COUNTS[q],
                            observed=128,reused=128,read_files=0,fts_used=False,fallback=None,
                            elapsed_ms=.000001))+"\n")
                elif args==("key","ctrl+a","ctrl+c"):
                    state["clip"]=(root/fixture.identity(probe,state["index"])[0]).read_bytes()
                elif args==("key","Right"):
                    pass
                else:
                    self.fail(str(args))

            samples=[]
            result=shared.check(probe,atspi,current,
                lambda title:title==fixture.identity(probe,state["index"])[1],
                send,RuntimeError,root,samples,lambda:state["clip"],trace,
                lambda q:state.update(clip=q.encode()),fixture=fixture)
            self.assertEqual(result,fixture.SUCCESS)
            self.assertEqual(pasted,list(fixture.COUNTS)*4+["tag:rust","tag:tag"])
            self.assertEqual(opened,[1,2,6]*4+[1])
            self.assertEqual(len(samples),3)
            self.assertNotEqual((root/"a.txt").stat().st_ino,inode)
            self.assertEqual({p.name:p.read_bytes() for p in root.glob("*.txt")},original)
            self.assertEqual(state["index"],1)


if __name__ == "__main__":
    unittest.main()
