"""Check the native queue fixture's bounded AT-SPI walk without a display."""
import ast
from pathlib import Path
from types import SimpleNamespace
import unittest

SOURCE = Path(__file__).with_name("gtk-queue.py")


class QueueLookupTests(unittest.TestCase):
    def lookup(self, root):
        node = next(n for n in ast.walk(ast.parse(SOURCE.read_text()))
                    if isinstance(n, ast.FunctionDef) and n.name == "nodes")
        scope = dict(pyatspi=SimpleNamespace(
            Registry=SimpleNamespace(getDesktop=lambda _: root)),
            process=SimpleNamespace(pid=7))
        exec(compile(ast.Module(body=[node], type_ignores=[]),
                     str(SOURCE), "exec"), scope)
        return scope["nodes"]()

    class Node:
        def __init__(self, pid, children=(), fail=None):
            self.pid, self.children, self.fail = pid, children, fail
        @property
        def childCount(self):
            return len(self.children)
        def __getitem__(self, index):
            if index == self.fail:
                raise RuntimeError("disappearing child")
            return self.children[index]
        def get_process_id(self):
            return self.pid

    def test_missing_child_does_not_hide_owned_siblings(self):
        first, second = self.Node(7), self.Node(7)
        foreign = self.Node(8, (second,))
        root = self.Node(0, (first, None, foreign))
        self.assertEqual(self.lookup(root), [second, first])

    def test_null_desktop_has_no_actionable_target(self):
        self.assertEqual(self.lookup(None), [])

    def test_partial_children_and_owner_filter_preserved(self):
        kept = self.Node(7)
        root = self.Node(0, (kept, None, self.Node(7)), fail=2)
        self.assertEqual(self.lookup(root), [kept])

    def test_existing_child_and_visit_bounds_preserved(self):
        children = [self.Node(7) for _ in range(101)]
        self.assertEqual(self.lookup(self.Node(0, children)), children[:100][::-1])
        root = self.Node(7)
        for _ in range(1501):
            root = self.Node(7, (root,))
        self.assertEqual(len(self.lookup(root)), 1500)


if __name__ == "__main__":
    unittest.main()
