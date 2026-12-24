import unittest
from copy import deepcopy
from summarize_empty_filter import summarize, ORDER, SUCCESS, KEYS


class EmptyFilterSummary(unittest.TestCase):
    def fixture(self):
        return [dict(variant=variant, outcome=SUCCESS,backend="x11",notes=2048,
                     warm_index=True,samples=[dict(zip(KEYS,(1.+i,2.+i,3.+i))) for i in range(3)])
                for variant in ORDER]

    def test_complete_abba(self):
        result=summarize(self.fixture(),"a"*40,"b"*40)
        self.assertEqual(result["metrics_ms"][KEYS[0]]["candidate"],dict(count=6,p50=2.,p95_nearest_rank=3.))

    def test_reject_partial_misordered_or_invalid(self):
        cases=[]
        for key,value in (("variant","candidate"),("outcome","failed"),("notes",1000),("warm_index",False),("samples",[])):
            receipt=self.fixture()
            receipt[0][key]=value
            cases.append(receipt)
        receipt=self.fixture()
        receipt[0]["samples"][0][KEYS[0]]=4
        cases.append(receipt)
        receipt=self.fixture()
        receipt[0]["samples"][0][KEYS[0]]=float("nan")
        cases.append(receipt)
        for receipt in cases:
            with self.assertRaises(ValueError):
                summarize(receipt,"a"*40,"b"*40)
        with self.assertRaises(ValueError):
            summarize(self.fixture(),"a"*40,"a"*40)


class EmptyFilterProbeContract(unittest.TestCase):
    def test_timing_excludes_copy_and_stale_row_cannot_open(self):
        import tempfile
        from pathlib import Path
        from types import SimpleNamespace
        from enum import Enum, auto
        from probe import (
            empty_filter_benchmark, INITIAL, TARGET, SEARCH, EDITOR,
            EMPTY_FILTER_TERM, EMPTY_BULK_FIRST, EMPTY_BULK_SECOND,
        )

        Role = Enum("Role", "ENTRY TEXT DOCUMENT_TEXT PUSH_BUTTON LIST_ITEM LABEL STATIC DIALOG")
        State = Enum("State", "FOCUSED SHOWING")
        atspi = SimpleNamespace(Role=Role, StateType=State, CoordType=SimpleNamespace(WINDOW=0))
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary)/"data"/"jwm"/"notes"
            root.mkdir(parents=True)
            source=root/"a.txt"
            target=root/"z.txt"
            source.write_text(INITIAL+"\n"+EMPTY_FILTER_TERM+"\n")
            target.write_text(TARGET+"\nunique open target\n")
            original_inode=source.stat().st_ino
            state={"filter":False,"focus":EDITOR,"title":INITIAL,"clipboard":b"","copies":0}

            class Node:
                def __init__(self,name,role,children=(),position=0,action=None):
                    self.name,self.role,self.children,self.position,self.action=name,role,list(children),position,action
                def clear_cache(self): pass
                def get_child_count(self): return len(self.children)
                def get_child_at_index(self,index): return self.children[index]
                def get_role(self): return self.role
                def get_name(self): return self.name
                def get_state_set(self):
                    return SimpleNamespace(contains=lambda value: value==State.SHOWING or self.name==state["focus"])
                def get_action_iface(self): return self if self.action else None
                def get_n_actions(self): return 1
                def get_action_name(self,_): return "click"
                def do_action(self,_): return self.action()
                def get_component_iface(self):
                    return SimpleNamespace(get_extents=lambda _:SimpleNamespace(width=220,height=40,y=self.position))

            def select(title):
                if title==INITIAL and source.stat().st_ino!=original_inode:
                    return False
                state.update(title=title,focus=EDITOR)
                return True

            def current():
                names=[INITIAL] if state["filter"] else [INITIAL,TARGET,EMPTY_BULK_FIRST,EMPTY_BULK_SECOND]
                nodes=[Node(SEARCH,Role.ENTRY),Node(EDITOR,Role.DOCUMENT_TEXT)]
                for position,title in enumerate(names):
                    nodes.append(Node(title,Role.PUSH_BUTTON,position=position*40,
                                      action=lambda title=title:select(title)))
                return Node("root",Role.LABEL,nodes)

            def send(*args):
                if args==("key","ctrl+f"):
                    state["focus"]=SEARCH
                elif args==("key","ctrl+a","BackSpace"):
                    state["filter"]=False
                elif args==("type","--",EMPTY_FILTER_TERM):
                    state["filter"]=True
                elif args==("key","ctrl+a","ctrl+c"):
                    state["clipboard"]=(source if state["title"]==INITIAL else target).read_bytes()
                    state["copies"]+=1
                elif args==("key","Right"):
                    pass
                else:
                    self.fail(f"unexpected test input: {args}")
            samples=[]
            result=empty_filter_benchmark(atspi,current,lambda title:state["title"]==title,
                                          send,RuntimeError,root,samples,lambda:state["clipboard"])
            self.assertEqual(result,SUCCESS)
            self.assertEqual(len(samples),3)
            self.assertEqual(state["title"],TARGET)
            self.assertGreaterEqual(state["copies"],4)
            self.assertNotEqual(source.stat().st_ino,original_inode)
