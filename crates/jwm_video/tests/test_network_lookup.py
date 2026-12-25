"""Check the production Open URL polling path without GTK or an X server."""
import ast
from collections import deque
from pathlib import Path
from types import SimpleNamespace
import unittest

SOURCE = Path(__file__).with_name("gtk-network.py")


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
        def owned_tree():
            calls.append("tree")
            return nodes

        clock = iter([1.0, 5.2, 5.4])
        namespace = dict(nodes=owned_tree, time=SimpleNamespace(monotonic=lambda: next(clock)),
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
