#!/usr/bin/env python3
"""Exercise result geometry and retained search evidence without running a GUI."""

import copy
import importlib.util
from pathlib import Path
import time
import unittest


MODULE = Path(__file__).with_name("search_benchmark_native.py")
SPEC = importlib.util.spec_from_file_location("native_search_driver", MODULE)
NATIVE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(NATIVE)
AUDIT_SPEC = importlib.util.spec_from_file_location(
    "native_search_audit", MODULE.with_name("audit-search-benchmark.py"))
AUDIT = importlib.util.module_from_spec(AUDIT_SPEC)
AUDIT_SPEC.loader.exec_module(AUDIT)

ALPHA = "projects/alpha/records/机房交接.txt"
BETA = "projects/beta/records/机房交接.txt"
QUERY = "机房交接"


def surface():
    """The two real JWM result-row and path-label rectangles, with reduced IDs."""
    def node(identity, parent, role, name, bounds, children):
        return {"id": identity, "parent": parent, "role": role, "name": name,
                "text": name if role == "label" else "", "description": "",
                "bounds": bounds, "showing": True, "visible": True,
                "children": children}
    return {"monotonic_ns": time.monotonic_ns(),
            "coordinate_context": {"screen_bounds": [0, 0, 1600, 1000]}, "nodes": [
        node(0, None, "list", "", [16, 107, 658, 229], [1, 3]),
        node(1, 0, "list item", "", [18, 109, 658, 32], [2]),
        node(2, 1, "label", ALPHA, [18, 113, 654, 20], []),
        node(3, 0, "list item", "", [18, 141, 658, 32], [4]),
        node(4, 3, "label", BETA, [18, 145, 654, 20], []),
        node(5, None, "label", "第 1–2 项 · 已到最后一页", [16, 80, 658, 17], []),
    ]}


def unallocate(tree, row_id):
    # Exact placeholders retained in 10K trials 013/031 and 100K trial 025.
    tree["nodes"][row_id]["bounds"] = [16, 107, 4, 4]
    tree["nodes"][row_id + 1]["bounds"] = [16, 107, 0, 0]


class NativeGeometryRegression(unittest.TestCase):
    def setUp(self):
        self.driver = NATIVE.Native.__new__(NATIVE.Native)
        self.driver.app = "jwm-files"
        self.driver.scope = Path("/tmp/geometry-fixture/search-root")
        self.driver.targets = [BETA, ALPHA]
        self.driver.panel = "10"
        self.driver.query = QUERY
        self.driver.trace = {}
        self.driver.handles = {}
        self.driver.pump = lambda: None

    def rows(self, tree):
        return self.driver.result_rows(tree)

    def test_return_to_search_requires_same_window_query_order_and_selection(self):
        tree = restored_search()
        self.assertTrue(self.driver.retained_search(tree, [ALPHA, BETA], BETA))
        for change in ({"window": "11"}, {"title": "another window"}):
            self.assertFalse(self.driver.retained_search({**tree, **change}, [ALPHA, BETA], BETA))
        self.assertFalse(self.driver.retained_search(tree, [BETA, ALPHA], BETA))
        self.assertFalse(self.driver.retained_search(tree, [ALPHA, BETA], ALPHA))
        tree["nodes"][-1]["text"] = "unrelated query"
        self.assertFalse(self.driver.retained_search(tree, [ALPHA, BETA], BETA))

    def test_real_four_pixel_rows_and_zero_pixel_labels_are_not_ready(self):
        tree = surface()
        unallocate(tree, 1)
        unallocate(tree, 3)
        self.assertEqual([False, False], [item["ready"] for item in
                                         self.driver.result_geometry(tree, self.rows(tree))])

    def test_both_paths_need_their_own_allocated_row_and_label(self):
        tree = surface()
        unallocate(tree, 1)
        geometry = self.driver.result_geometry(tree, self.rows(tree))
        self.assertEqual([False, True], [item["ready"] for item in geometry])

    def test_valid_nonoverlapping_rows_are_ready(self):
        tree = surface()
        geometry = self.driver.result_geometry(tree, self.rows(tree))
        self.assertEqual([True, True], [item["ready"] for item in geometry])

    def test_overlapping_rows_are_not_distinguishable(self):
        tree = surface()
        tree["nodes"][3]["bounds"] = tree["nodes"][1]["bounds"].copy()
        tree["nodes"][4]["bounds"] = tree["nodes"][2]["bounds"].copy()
        self.assertFalse(any(item["ready"] for item in
                             self.driver.result_geometry(tree, self.rows(tree))))

    def test_path_label_cannot_belong_to_another_row(self):
        tree = surface()
        tree["nodes"][4]["bounds"] = tree["nodes"][2]["bounds"].copy()
        self.assertFalse(self.driver.result_geometry(tree, self.rows(tree))[1]["ready"])

    def test_path_and_row_must_fit_the_actual_framebuffer(self):
        tree = surface()
        tree["coordinate_context"]["screen_bounds"] = [0, 0, 200, 100]
        self.assertFalse(any(item["ready"] for item in
                             self.driver.result_geometry(tree, self.rows(tree))))

    def test_wrong_click_does_not_pass_the_selection_hit_test(self):
        tree = surface()
        rows = self.rows(tree)
        for row, geometry in zip(rows, self.driver.result_geometry(tree, rows)):
            row["geometry"] = geometry
        calls = []
        self.driver.action = lambda description, *args: calls.append((description, args))
        self.driver.click_result(rows[1], rows)
        self.assertEqual(("mousemove", "138", "157", "click", "1"), calls[0][1])
        wrong = copy.deepcopy(rows[1])
        wrong["node"]["bounds"] = [16, 107, 4, 4]
        with self.assertRaisesRegex(RuntimeError, "uniquely hit"):
            self.driver.click_result(wrong, [rows[0], wrong])
        self.assertEqual(1, len(calls))

    def test_capture_and_selection_wait_for_allocated_geometry(self):
        bad, good = surface(), surface()
        unallocate(bad, 1)
        unallocate(bad, 3)
        self.driver.deadline = time.monotonic() + 1
        self.driver.snapshot = lambda: good
        captures = []
        self.driver.capture = lambda stem, tree: (captures.append((stem, tree)), time.monotonic_ns())[1]
        rows, paths, first_ns, both_ns = self.driver.observe_rows("geometry-regression", bad)
        self.assertEqual([ALPHA, BETA], paths)
        self.assertEqual(first_ns, both_ns)
        self.assertEqual(1, len(captures))
        self.assertIs(good, captures[0][1])
        basis = [event for event in self.driver.trace["events"] if event["event"] == "result-selection-basis"]
        self.assertEqual(1, len(basis))
        self.assertIs(good, basis[0]["observed_tree"])
        self.assertTrue(all(row["geometry"]["ready"] for row in rows))


def restored_search():
    tree = surface()
    tree.update(window="10", title=NATIVE.SEARCH_TITLE, during_task_clock=False)
    tree["nodes"][3]["selected"] = True
    tree["nodes"].append({"id": 6, "editable": True, "showing": True, "visible": True,
                          "text": QUERY, "bounds": [16, 30, 658, 20], "children": []})
    return tree


class IndependentReuseAudit(unittest.TestCase):
    def test_reused_trial_proves_reset_and_return_on_the_original_xid(self):
        before = restored_search()
        before["monotonic_ns"] = 1
        reset = copy.deepcopy(before)
        reset["nodes"] = [{"id": 0, "showing": True, "role": "label", "text": "没有匹配的文件名。"},
                          {"id": 1, "editable": True, "showing": True, "text": NATIVE.RESET_QUERY}]
        reset["monotonic_ns"] = 2
        basis, after = copy.deepcopy(before), copy.deepcopy(before)
        after["monotonic_ns"] = 6
        events = [{"event": "previous-query-input-observed", "observed_tree": before},
                  {"event": "reset-query-cleared-results", "native_empty_state": reset},
                  {"event": "result-selection-basis", "observed_tree": basis},
                  {"event": "native-search-retained-after-open", "observed_tree": after,
                   "monotonic_ns": 7, "validation_started_ns": 5, "outside_task_clock": True}]
        row = {"surface": "reused", "query": QUERY, "result_paths": [ALPHA, BETA], "expected_target": BETA,
               "post_validation_timeout_ms": 60_000}
        actions = [{}, {}, {}, {"action": "select the instructed duplicate by its visible path"}, {}]
        report = {"evidence_errors": []}
        AUDIT.audit_jwm_direct_open(report, row, events, actions, 3, 4)
        self.assertEqual([], report["evidence_errors"])

        reset["window"] = "11"
        AUDIT.audit_jwm_direct_open(report, row, events, actions, 3, 4)
        self.assertEqual(["jwm-reused-search-state-invalid"], [error["code"] for error in report["evidence_errors"]])


if __name__ == "__main__":
    unittest.main()
