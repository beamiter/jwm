"""Check the production Open URL polling path without GTK or an X server."""
import ast
from collections import deque
from pathlib import Path
from types import SimpleNamespace
import unittest

SOURCE = Path(__file__).with_name("gtk-network.py")


class AtspiError(Exception):
    pass


GLib = SimpleNamespace(Error=AtspiError)


def functions_and_body():
    tree = ast.parse(SOURCE.read_text())
    body = next(node.body for node in tree.body if isinstance(node, ast.With)
                and any(isinstance(item, ast.FunctionDef) and item.name == "open_dialog"
                        for item in node.body))
    return {item.name: item for item in body if isinstance(item, ast.FunctionDef)}, body


class OpenLookupTests(unittest.TestCase):
    def test_open_attempt_reuses_exact_owned_lookup_and_one_action(self):
        functions, _ = functions_and_body()
        calls = []
        samples_seen = []

        class Button:
            def queryAction(self):
                calls.append("query")
                return self
            def doAction(self, index):
                calls.append(("action", index))
                return True

        def button(name, *, samples):
            calls.append(("lookup", name))
            samples.append({"matched": True})
            return Button()

        def wait(predicate, **kwargs):
            calls.append(("wait", kwargs.get("stage"), kwargs.get("context")))
            result = predicate()
            if "samples" in kwargs:
                samples_seen.append(kwargs["samples"])
                self.assertEqual(kwargs["watched"], ("Open URL…",))
            return result

        namespace = dict(deque=deque, button=button, wait=wait,
                         windows=lambda title: ["fixture-window"],
                         subprocess=SimpleNamespace(run=lambda args, **kw: calls.append(tuple(args))))
        exec(compile(ast.Module(body=[functions["open_dialog"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        self.assertEqual(namespace["open_dialog"]("fixture-url", attempt=2, previous_closed=True),
                         "fixture-window")
        self.assertEqual(calls, [
            ("wait", "find Open URL for click", {"open_attempt": 2, "prior_dialog_closed_observed": True}),
            ("lookup", "Open URL…"), "query", ("action", 0), ("wait", None, None),
            ("xdotool", "windowfocus", "--sync", "fixture-window"),
            ("xdotool", "type", "--clearmodifiers", "fixture-url"),
        ])
        self.assertEqual(samples_seen[0].maxlen, 8)
        self.assertEqual(list(samples_seen[0]), [{"matched": True}])

    def test_timeout_does_not_dispatch_or_open_dialog(self):
        functions, _ = functions_and_body()
        calls = []

        def wait(predicate, **kwargs):
            self.assertEqual(kwargs["context"], {"open_attempt": 3, "prior_dialog_closed_observed": None})
            self.assertFalse(predicate())
            raise AssertionError("original 12-second gate")

        namespace = dict(deque=deque, button=lambda name, **kwargs: None, wait=wait,
                         windows=lambda title: calls.append(title),
                         subprocess=SimpleNamespace(run=lambda *a, **kw: calls.append(a)))
        exec(compile(ast.Module(body=[functions["open_dialog"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        with self.assertRaisesRegex(AssertionError, "original 12-second gate"):
            namespace["open_dialog"]("fixture-url", attempt=3)
        self.assertEqual(calls, [])

    def test_button_timing_uses_the_same_single_tree_and_first_exact_match(self):
        functions, _ = functions_and_body()
        calls = []
        class Node:
            def __init__(self, role, name):
                self.role, self._name = role, name
            def getRoleName(self):
                calls.append(("role", self.role))
                return self.role
            @property
            def name(self):
                calls.append(("name", self._name))
                return self._name

        first = Node("push button", "Cancel network video")
        nodes = [Node("label", "Cancel network video"), first,
                 Node("push button", "Cancel network video")]
        def owned_tree(*, locations=None):
            calls.append("tree")
            if locations is not None:
                locations.extend({"depth": 2, "ordinals": (0, i)} for i in range(len(nodes)))
            return nodes

        clock = iter([1.0, 5.2, 5.4])
        namespace = dict(nodes=owned_tree, GLib=GLib, time=SimpleNamespace(monotonic=lambda: next(clock)),
                         lookup_failure=lambda *_: self.fail("unexpected lookup error"))
        exec(compile(ast.Module(body=[functions["button"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        samples = deque(maxlen=8)
        self.assertIs(namespace["button"]("Cancel network video", samples=samples), first)
        self.assertEqual(calls, ["tree", ("role", "label"), ("role", "push button"),
                                 ("name", "Cancel network video")])
        self.assertEqual(samples[0]["tree_ms"], 4200.0)
        self.assertEqual(samples[0]["lookup_ms"], 4400.0)
        self.assertEqual(samples[0]["owned_nodes"], 3)

    def test_unreadable_role_skips_only_a_proven_different_name(self):
        functions, _ = functions_and_body()
        target = "Cancel network video"

        class Node:
            def __init__(self, name, role=None):
                self._name, self.role = name, role

            def getRoleName(self):
                if self.role is None:
                    raise AtspiError("role unavailable")
                return self.role

            @property
            def name(self):
                if isinstance(self._name, Exception):
                    raise self._name
                return self._name

        correct = Node(target, "push button")
        for other, succeeds in [("Unrelated control", True), (target, False),
                                 ("", False), (None, False),
                                 (AtspiError("name unavailable"), False)]:
            with self.subTest(other=other):
                clock = iter([1.0, 1.1, 1.2])
                samples = deque(maxlen=8)
                nodes = [Node(other), correct]
                def owned_tree(*, locations):
                    locations.extend([{"depth": 2}, {"depth": 3}])
                    return nodes
                namespace = dict(nodes=owned_tree, GLib=GLib,
                    time=SimpleNamespace(monotonic=lambda: next(clock)),
                    lookup_failure=lambda sample, error: sample.update(lookup_error=type(error).__name__))
                exec(compile(ast.Module(body=[functions["button"]], type_ignores=[]),
                             str(SOURCE), "exec"), namespace)
                if succeeds:
                    self.assertIs(namespace["button"](target, samples=samples), correct)
                    self.assertEqual(samples[0]["nonmatching_role_errors"], 1)
                    self.assertTrue(samples[0]["matched"])
                    self.assertNotIn("Unrelated control", str(samples))
                else:
                    with self.assertRaises(AtspiError):
                        namespace["button"](target, samples=samples)
                    self.assertNotIn("matched", samples[0])
                    self.assertNotIn("nonmatching_role_errors", samples[0])

    def test_structural_walk_preserves_original_calls_order_and_partial_children(self):
        functions, _ = functions_and_body()
        calls = []

        class Node:
            def __init__(self, tag, pid, children=(), fail=None):
                self.tag, self.pid, self.children, self.fail = tag, pid, children, fail
            @property
            def childCount(self):
                calls.append(("count", self.tag))
                return len(self.children)
            def __getitem__(self, index):
                calls.append(("child", self.tag, index))
                if index == self.fail:
                    raise RuntimeError("private proxy failure")
                return self.children[index]
            def get_process_id(self):
                calls.append(("pid", self.tag))
                return self.pid

        foreign = Node("foreign", 4)
        kept = Node("kept", 7)
        omitted = Node("omitted", 7)
        frame = Node("frame", 7, (kept, omitted), fail=1)
        root = Node("root", 0, (foreign, frame))
        namespace = dict(pyatspi=SimpleNamespace(Registry=SimpleNamespace(getDesktop=lambda _: root)),
                         process=SimpleNamespace(pid=7))
        exec(compile(ast.Module(body=[functions["nodes"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        locations = []
        self.assertEqual(namespace["nodes"](locations=locations), [frame, kept])
        self.assertEqual(locations, [
            {"depth":1, "ordinals":(1,), "parent_visit":0, "ordinals_truncated":False},
            {"depth":2, "ordinals":(1,0), "parent_visit":1, "ordinals_truncated":False},
        ])
        self.assertEqual(calls, [
            ("count","root"),("child","root",0),("child","root",1),
            ("count","frame"),("child","frame",0),("child","frame",1),
            ("count","kept"),("count","foreign"),("pid","root"),("pid","frame"),
            ("pid","kept"),("pid","foreign"),
        ])

    def test_structural_location_is_bounded_at_deep_nodes(self):
        functions, _ = functions_and_body()
        class Node:
            def __init__(self, child=None):
                self.child = child
            @property
            def childCount(self):
                return int(self.child is not None)
            def __getitem__(self, index):
                assert index == 0
                return self.child
            def get_process_id(self):
                return 7

        root = Node()
        for _ in range(40):
            root = Node(root)
        namespace = dict(pyatspi=SimpleNamespace(Registry=SimpleNamespace(getDesktop=lambda _: root)),
                         process=SimpleNamespace(pid=7))
        exec(compile(ast.Module(body=[functions["nodes"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        locations = []
        self.assertEqual(len(namespace["nodes"](locations=locations)), 41)
        self.assertEqual(locations[-1], {"depth": 40, "ordinals": (0,)*8,
                                         "parent_visit": 39, "ordinals_truncated": True})
        self.assertFalse(locations[8]["ordinals_truncated"])
        self.assertTrue(locations[9]["ordinals_truncated"])

    def test_role_failure_records_location_without_querying_later_target(self):
        functions, _ = functions_and_body()
        calls = []
        class Node:
            def getRoleName(self):
                calls.append("role")
                raise RuntimeError("private error text")
        def owned_tree(*, locations):
            calls.append("tree")
            locations.extend([{"depth": 3, "ordinals": (1, 0, 45)}, {"depth": 2}])
            return [Node(), object()]
        def lookup_failure(sample, error):
            sample["lookup_error"] = type(error).__name__
        clock = iter([1.0, 2.0, 3.0])
        namespace = dict(nodes=owned_tree, GLib=GLib, time=SimpleNamespace(monotonic=lambda: next(clock)),
                         lookup_failure=lookup_failure)
        exec(compile(ast.Module(body=[functions["button"]], type_ignores=[]),
                     str(SOURCE), "exec"), namespace)
        samples = deque(maxlen=8)
        with self.assertRaises(RuntimeError):
            namespace["button"]("Open URL…", samples=samples)
        self.assertEqual(calls, ["tree", "role"])
        self.assertEqual(samples[0]["phase"], "role")
        self.assertEqual(samples[0]["node_location"], {"depth": 3, "ordinals": (1, 0, 45)})
        self.assertNotIn("private error text", str(samples))

    def test_cancel_lookup_retains_original_action_and_full_latency_gate(self):
        _, body = functions_and_body()
        scenario = next(item for item in body if isinstance(item, ast.Try)
                        and any(isinstance(node, ast.Assign)
                                and any(isinstance(target, ast.Name) and target.id == "began"
                                        for target in node.targets)
                                for node in item.body))
        start = next(i for i, node in enumerate(scenario.body)
                     if isinstance(node, ast.Assign)
                     and any(isinstance(target, ast.Name) and target.id == "cancel_samples"
                             for target in node.targets))
        end = next(i for i, node in enumerate(scenario.body[start:], start)
                   if isinstance(node, ast.Assert) and ast.unparse(node.test) == "stopped - began < 1.0")
        statement = ast.Module(body=scenario.body[start:end + 1], type_ignores=[])
        calls = []
        receipt = []

        class Button:
            def queryAction(self):
                calls.append("query")
                return self
            def doAction(self, index):
                calls.append(("action", index))
                return True

        def button(name, *, samples):
            self.assertEqual(name, "Cancel network video")
            self.assertEqual(samples.maxlen, 8)
            samples.append({"matched": True, "tree_ms": 4200.0, "lookup_ms": 4400.0})
            return Button()

        def wait(predicate, **kwargs):
            calls.append(("wait", kwargs.get("stage")))
            return predicate()

        clock = iter([0.0, 4.4, 4.5, 4.6])
        namespace = dict(deque=deque, time=SimpleNamespace(monotonic=lambda: next(clock)),
                         button=button, wait=wait, value=lambda name: "Stopped",
                         json=__import__("json"), print=lambda message, **kwargs: receipt.append(message))
        with self.assertRaises(AssertionError):
            exec(compile(statement, str(SOURCE), "exec"), namespace)
        self.assertEqual(calls, [("wait", "find control for click"), "query", ("action", 0), ("wait", None)])
        self.assertTrue(receipt[-1].startswith("NETWORK_CANCEL_SLOW "))
        self.assertIn('"tree_ms": 4200.0', receipt[-1])

    def test_call_sites_record_only_existing_dialog_closed_witnesses(self):
        _, body = functions_and_body()
        calls = [node for item in body if isinstance(item, ast.Try) for node in ast.walk(item)
                 if isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                 and node.func.id in ("open_dialog", "open_url")]
        ordered = sorted(calls, key=lambda node: (node.lineno, node.col_offset))
        self.assertEqual([next(k.value.value for k in node.keywords if k.arg == "attempt")
                          for node in ordered], list(range(1, 7)))
        self.assertEqual([next((k.value.value for k in node.keywords if k.arg == "previous_closed"), None)
                          for node in ordered], [None, True, None, True, True, True])


if __name__ == "__main__":
    unittest.main()
