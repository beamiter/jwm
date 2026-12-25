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
