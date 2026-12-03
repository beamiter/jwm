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


class IndependentResultCropAudit(unittest.TestCase):
    def setUp(self):
        self.tree = surface()
        for row_id, target in ((1, ALPHA), (3, BETA)):
            row, label = self.tree["nodes"][row_id:row_id + 2]
            row.update(role="table row", name=target.rsplit("/", 1)[1])
            directory = target.rsplit("/", 1)[0] + "/"
            label.update(name=directory, text=directory)

    def crops(self, kind="first-and-both"):
        return AUDIT.nautilus_result_crops(self.tree, (1600, 1000), (ALPHA, BETA), kind)

    def test_crop_stays_inside_its_accessible_result_row(self):
        crops = self.crops()
        self.assertEqual([1, 3], [crop["row_id"] for crop in crops])
        self.assertEqual([[18, 116, 672, 138], [18, 148, 672, 170]],
                         [crop["source_crop_ltrb"] for crop in crops])
        self.tree["nodes"][2]["bounds"][1] += 6
        self.assertEqual(141, self.crops()[0]["source_crop_ltrb"][3])

    def test_crop_rejects_invalid_overlapping_or_ambiguous_geometry(self):
        original = copy.deepcopy(self.tree)
        for node_id, changes in (
            (2, {"bounds": [18, 113, 0, 0]}),
            (2, {"bounds": [18, 113, 1800, 20]}),
            (2, {"visible": False}),
            (2, {"parent": 2}),
            (3, {"bounds": [18, 135, 658, 38]}),
            (3, {"name": "unrelated.txt"}),
            (5, {"name": "projects/alpha/records/", "text": "projects/alpha/records/"}),
        ):
            with self.subTest(node=node_id, changes=changes):
                self.tree = copy.deepcopy(original)
                self.tree["nodes"][node_id].update(changes)
                self.assertEqual([], self.crops())
        self.tree = original
        self.tree["coordinate_context"]["screen_bounds"][2] = 800
        self.assertEqual([], self.crops())

    def test_first_can_crop_one_result_but_both_requires_two(self):
        self.tree["nodes"][4]["showing"] = False
        self.assertEqual(1, len(self.crops("first")))
        self.assertEqual([], self.crops())

    def test_fallback_requires_exact_pixel_text_from_each_cropped_row(self):
        crops = self.crops()
        frame = {"kind": "first-and-both", "ocr_key": "source", "tree_sha256": "original-tree",
                 "result_path_ocr_crops": crops}
        raw = {"source": {"returncode": 0, "text": "projects/beta/records/",
                          "ocr_text_file": "ocr/source.txt"}}
        report = {"frames": [frame], "ocr_checks": [], "evidence_errors": []}
        jobs = AUDIT.crop_jobs_for_result_misses([report], raw, {"source": Path("image.png")})
        self.assertEqual(2, len(jobs))
        for alpha_text, beta_text, expected in (
            ("projects/alpha/records/", "projects/beta/records/", "ocr_supported"),
            ("", "projects/beta/records/", "needs_manual_review"),
            ("alpha", "projects/beta/records/", "needs_manual_review"),
            ("projects/alpha/records", "projects/beta/records/", "needs_manual_review"),
            ("projects/beta/records/", "projects/alpha/records/", "needs_manual_review"),
        ):
            with self.subTest(alpha=alpha_text, beta=beta_text):
                report["ocr_checks"] = []
                results = {crop["ocr_key"]: {"returncode": 0, "text": value}
                           for crop, value in zip(crops, (alpha_text, beta_text))}
                AUDIT.apply_ocr(report, raw, results)
                self.assertEqual(expected, report["visual_review"])
                check = report["ocr_checks"][0]
                self.assertEqual("ocr/source.txt", check["ocr_text_file"])
                self.assertFalse(check["checks"]["contains_alpha"])
                self.assertEqual("original-tree", check["result_path_crop_ocr"]["tree_sha256"])

    def test_raw_crops_never_replace_opened_payload_check(self):
        crops = [{**crop, "ocr_key": str(index)} for index, crop in enumerate(self.crops())]
        frame = {"kind": "opened", "ocr_key": "source", "tree_sha256": "original-tree",
                 "result_path_ocr_crops": crops}
        raw = {"source": {"returncode": 0, "text": "alpha-proof-470", "ocr_text_file": "ocr/source.txt"}}
        report = {"frames": [frame], "ocr_checks": [], "evidence_errors": [],
                  "expected_content": "alpha-proof-4701"}
        self.assertEqual({}, AUDIT.crop_jobs_for_result_misses([report], raw, {"source": Path("image.png")}))
        results = {crop["ocr_key"]: {"returncode": 0, "text": crop["target_directory"]} for crop in crops}
        AUDIT.apply_ocr(report, raw, results)
        self.assertEqual("needs_manual_review", report["visual_review"])
        self.assertNotIn("result_path_crop_ocr", report["ocr_checks"][0])


class IndependentNemoCropAudit(unittest.TestCase):
    scope = "/tmp/jwm-sb-47141849210/corpora/100000/search-root"

    def setUp(self):
        def node(identity, parent, role, name, bounds):
            return {"id": identity, "parent": parent, "role": role, "name": name, "text": name,
                    "showing": True, "visible": True, "bounds": bounds, "bounds_screen": bounds.copy()}

        self.directories = [str(Path(self.scope) / Path(target).parent) for target in (ALPHA, BETA)]
        basename = Path(ALPHA).name
        self.tree = {"coordinate_context": {"method": "gtk3-screen", "screen_bounds": [0, 0, 1600, 1000]},
                     "nodes": [
                         node(0, None, "tree table", "List View", [171, 162, 1429, 799]),
                         node(1, 0, "table column header", "Name", [171, 162, 231, 25]),
                         node(2, 0, "table column header", "Location", [402, 162, 1198, 25]),
                         node(3, 0, "table cell", "", [211, 188, 189, 24]),
                         node(4, 3, "table cell", basename, [227, 188, 215, 24]),
                         node(5, 0, "table cell", self.directories[0], [404, 188, 1194, 24]),
                         node(6, 0, "table cell", "", [211, 214, 189, 24]),
                         node(7, 6, "table cell", basename, [227, 214, 215, 24]),
                         node(8, 0, "table cell", self.directories[1], [404, 214, 1194, 24]),
                     ]}

    def crops(self, kind="first-and-both", scope=scope):
        return AUDIT.nemo_result_crops(self.tree, (1600, 1000), (ALPHA, BETA), scope, kind)

    def test_exact_absolute_locations_are_bound_to_distinct_name_rows(self):
        crops = self.crops()
        self.assertEqual(self.directories, [crop["target_directory"] for crop in crops])
        self.assertEqual([4, 7], [crop["name_cell_id"] for crop in crops])
        self.assertEqual([5, 8], [crop["location_cell_id"] for crop in crops])
        self.assertEqual([[404, 188, 1598, 212], [404, 214, 1598, 238]],
                         [crop["source_crop_ltrb"] for crop in crops])
        self.assertEqual([], self.crops(scope=self.scope.replace("47141849210", "47122791141")))
        self.tree["nodes"][8]["showing"] = False
        self.assertEqual([], self.crops())
        self.assertEqual(self.directories[:1], [crop["target_directory"] for crop in self.crops("first")])

    def test_rejects_unsubstantiated_or_ambiguous_table_geometry(self):
        original = self.tree
        for node_id, changes in (
            (5, {"parent": 3}),
            (5, {"bounds_screen": [0, 0, 1194, 24]}),
            (5, {"bounds": [395, 188, 1194, 24], "bounds_screen": [395, 188, 1194, 24]}),
            (5, {"bounds": [404, 188, 0, 0], "bounds_screen": [404, 188, 0, 0]}),
            (4, {"name": "wrong.txt", "text": "wrong.txt"}),
            (4, {"bounds": [401, 188, 215, 24], "bounds_screen": [401, 188, 215, 24]}),
            (4, {"bounds": [227, 189, 215, 24], "bounds_screen": [227, 189, 215, 24]}),
            (7, {"bounds": [227, 188, 215, 24], "bounds_screen": [227, 188, 215, 24]}),
            (8, {"name": self.directories[0], "text": self.directories[0]}),
            (8, {"role": "table column header", "name": "Location"}),
        ):
            with self.subTest(node=node_id, changes=changes):
                self.tree = copy.deepcopy(original)
                self.tree["nodes"][node_id].update(changes)
                self.assertEqual([], self.crops())

    def test_rejects_a_different_visible_cell_overlapping_either_slot(self):
        for identity, box in ((3, [211, 189, 189, 22]), (5, [404, 189, 1194, 22])):
            with self.subTest(identity=identity):
                original = self.tree["nodes"]
                overlapping = {**original[identity], "id": 99, "name": "/same-row/other",
                               "text": "/same-row/other", "bounds": box, "bounds_screen": box}
                self.tree["nodes"] = original + [overlapping]
                self.assertEqual([], self.crops())
                self.tree["nodes"] = original

        original = self.tree["nodes"]
        location = original[5]
        self.tree["nodes"] = original + [{**location, "id": 99, "name": "/ambiguous/other",
                                          "text": "/ambiguous/other", "bounds": [404, 250, 1194, 24]}]
        self.assertEqual([], self.crops())

    def test_ocr_rejects_a_suffix_from_the_wrong_scope_or_wrong_row(self):
        crops = [{**crop, "ocr_key": str(index)} for index, crop in enumerate(self.crops())]
        frame = {"kind": "first-and-both", "ocr_key": "source", "tree_sha256": "original-tree",
                 "result_path_ocr_crops": crops}
        raw = {"source": {"returncode": 0, "text": self.directories[1], "ocr_text_file": "ocr/source.txt"}}
        for texts, status in (
            (self.directories, "ocr_supported"),
            (self.directories[::-1], "needs_manual_review"),
            ([self.directories[0].replace("47141849210", "47122791141"), self.directories[1]],
             "needs_manual_review"),
            (["projects/alpha/records", self.directories[1]], "needs_manual_review"),
            (["", self.directories[1]], "needs_manual_review"),
        ):
            with self.subTest(texts=texts):
                report = {"frames": [frame], "ocr_checks": []}
                results = {str(index): {"returncode": 0, "text": value}
                           for index, value in enumerate(texts)}
                AUDIT.apply_ocr(report, raw, results)
                self.assertEqual(status, report["visual_review"])


if __name__ == "__main__":
    unittest.main()
