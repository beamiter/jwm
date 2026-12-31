"""Fixture integrity, fake transport sequencing, and strict receipt tests."""
import copy
from enum import Enum
import json
from pathlib import Path
import tempfile
import subprocess
import sys
from types import SimpleNamespace
import unittest

import probe
import saturated_tags as sat


class SaturatedTagTests(unittest.TestCase):
    def test_fixture(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            sat.write_fixture(probe, root)
            original = {path.name: path.read_bytes() for path in root.glob("*.txt")}
            sat.verify_fixture(probe, original)
            self.assertEqual(len(original), 128)
            self.assertEqual(sum(b"<!-- jwm-tags: comment -->" in body for body in original.values()), 32)
            self.assertTrue(all(sat.PREFIX.encode() in body and body.count(b"#late ") == 2048
                                for body in original.values()))
            self.assertEqual([sat.identity(probe, i)[0] for i in range(128)],
                             [p.name for p in sorted(root.glob("*.txt"), key=lambda p: -p.stat().st_mtime_ns)])
            for q, count in sat.COUNTS.items():
                self.assertEqual(len(sat.expected_indices(q)), count)
            original["a.txt"] += b" extra"
            with self.assertRaises(probe.ProbeError):
                sat.verify_fixture(probe, original)

    def test_receipts(self):
        receipts = [dict(variant=v, outcome=sat.SUCCESS, backend="x11", notes=128,
                         gtk_positive_control="action-observed", warm_index=True,
                         saturated_tags_fixture=True, samples=[{
                            q: dict(matches=n, visible_to_actionable_ms=8., worker_ms=3.)
                            for q, n in sat.COUNTS.items()} for _ in range(3)])
                    for v in sat.ORDER]
        result = sat.summarize(receipts, "a"*40, "b"*40)
        self.assertEqual(result["metrics_ms"]["tag:late"]["candidate"]["worker_ms"],
                         dict(count=6, p50=3., p95_nearest_rank=3.))
        for field, bad in (("matches", False), ("matches", 1),
                           ("worker_ms", 9.), ("worker_ms", float("nan"))):
            corrupt = copy.deepcopy(receipts)
            corrupt[0]["samples"][0]["tag:late"][field] = bad
            with self.assertRaises(ValueError):
                sat.summarize(corrupt, "a"*40, "b"*40)
        for field, bad in (("saturated_tags_fixture", False), ("variant", "candidate"),
                           ("outcome", "other"), ("notes", 2048)):
            corrupt = copy.deepcopy(receipts)
            corrupt[0][field] = bad
            with self.assertRaises(ValueError):
                sat.summarize(corrupt, "a"*40, "b"*40)

    def test_receipt_is_exclusive_and_single_json(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"session.jsonl"
            result = dict(outcome=sat.SUCCESS, variant="baseline")
            with self.assertRaises(ValueError):
                sat.write_receipt(path, dict(outcome="failure"))
            self.assertFalse(path.exists())
            sat.write_receipt(path, result)
            self.assertEqual(json.loads(path.read_text()), result)
            self.assertEqual(len(path.read_text().splitlines()), 1)
            with self.assertRaises(FileExistsError):
                sat.write_receipt(path, dict(outcome=sat.SUCCESS, variant="candidate"))
            self.assertEqual(json.loads(path.read_text()), result)

    def test_summary_cli_rejects_missing_truncated_and_duplicate_receipts(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            paths = [root/f"session-{i}.jsonl" for i in range(4)]
            for path, variant in zip(paths, sat.ORDER):
                sample = {q: dict(matches=n, visible_to_actionable_ms=8., worker_ms=3.)
                          for q, n in sat.COUNTS.items()}
                sat.write_receipt(path, dict(variant=variant, outcome=sat.SUCCESS,
                    backend="x11", notes=128, gtk_positive_control="action-observed",
                    warm_index=True, saturated_tags_fixture=True, samples=[sample]*3))
                path.with_suffix(".log").write_text("SpiRegistry daemon is running\n")
            output = root/"summary.json"
            argv = [sys.executable, sat.__file__, *map(str, paths), "--baseline-sha", "a"*40,
                    "--candidate-sha", "b"*40, "--output", str(output)]
            run = lambda: subprocess.run(argv, capture_output=True, timeout=5)
            self.assertEqual(run().returncode, 0)
            self.assertEqual(json.loads(output.read_text())["order"], list(sat.ORDER))
            valid = paths[0].read_text()
            for invalid in (None, valid[:20], valid + valid):
                output.unlink(missing_ok=True)
                paths[0].unlink(missing_ok=True)
                if invalid is not None:
                    paths[0].write_text(invalid)
                self.assertNotEqual(run().returncode, 0)
                self.assertFalse(output.exists())
            paths[0].write_text(valid)
            self.assertEqual(run().returncode, 0)

    def test_trace_strict_count(self):
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory)/"trace"
            base = dict(matches=0, observed=128, reused=128, read_files=0,
                        fts_used=False, fallback=None, elapsed_ms=1)
            def line(record):
                return "JWM_NOTES_SEARCH "+json.dumps(record)+"\n"
            prefix = line(base)
            trace.write_text(prefix+line(dict(base, observed=2048))+
                             line(dict(base, matches=False))+line(dict(base, read_files=1))+
                             line(dict(base, fts_used=True))+line(dict(base, fallback="error"))+
                             line(base)+line(base).rstrip("\n"))
            self.assertEqual(list(sat.records(trace, len(prefix), 0)), [base])

    def test_control_flow(self):
        roles = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL DIALOG PANEL")
        states = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=roles, StateType=states,
                                CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)/"data"/"jwm"/"notes"
            root.mkdir(parents=True)
            sat.write_fixture(probe,root)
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
                indices=list(range(128)) if not q else [0] if q==probe.EMPTY_FILTER_TERM else sat.expected_indices(q)
                group=Node("搜索结果",roles.PANEL,children=[
                    Node(sat.identity(probe,i)[1],roles.PUSH_BUTTON,i,p*40)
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
                        stream.write("JWM_NOTES_SEARCH "+json.dumps(dict(matches=sat.COUNTS[q],
                            observed=128,reused=128,read_files=0,fts_used=False,fallback=None,
                            elapsed_ms=.000001))+"\n")
                elif args==("key","ctrl+a","ctrl+c"):
                    state["clip"]=(root/sat.identity(probe,state["index"])[0]).read_bytes()
                elif args==("key","Right"):
                    pass
                else:
                    self.fail(str(args))

            samples=[]
            result=sat.check(probe,atspi,current,
                lambda title:title==sat.identity(probe,state["index"])[1],
                send,RuntimeError,root,samples,lambda:state["clip"],trace,
                lambda q:state.update(clip=q.encode()))
            self.assertEqual(result,sat.SUCCESS)
            self.assertEqual(pasted,list(sat.COUNTS)*4+["tag:t63","tag:t0"])
            self.assertEqual(opened,[1,2,4]*4+[1])
            self.assertEqual(len(samples),3)
            self.assertNotEqual((root/"a.txt").stat().st_ino,inode)
            self.assertEqual({p.name:p.read_bytes() for p in root.glob("*.txt")},original)
            self.assertEqual(state["index"],1)


if __name__ == "__main__":
    unittest.main()
