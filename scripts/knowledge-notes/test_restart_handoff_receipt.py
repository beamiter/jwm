import unittest
from restart_handoff_receipt import Node, summarize, snapshot


def node(path, role, name="", *, showing=True, sensitive=True, selected=False,
         focused=False, actionable=False):
    return Node(path, role, name, showing, sensitive, selected, focused, actionable)


class RestartReceiptTests(unittest.TestCase):
    def test_same_row_identity_not_neighbor_or_sidebar(self):
        nodes = [
            node((0,), "row", selected=True),
            node((0, 0), "label", "note.md"),
            node((0, 1), "label", "/fixture/other"),
            node((1,), "row", focused=True),
            node((1, 0), "label", "note.md"),
            node((1, 1), "label", "/fixture/notebook"),
            node((2,), "label", "/fixture/notebook"),
        ]
        got = summarize(nodes, "note.md", "/fixture/notebook", "/fixture/notebook/note.md")
        self.assertEqual(got["exact_row_count"], 1)
        self.assertEqual(got["exact_rows"], [
            {"showing": True, "sensitive": True, "selected": False, "focused": True}])
        self.assertFalse(got["reader_fixture_path_label"])

    def test_reader_path_and_edit_action_are_separate_witnesses(self):
        nodes = [
            node((0,), "label", "/fixture/notebook/note.md"),
            node((1,), "label", "正在核对来源…"),
            node((2,), "button", "在 Notes 中编辑", sensitive=False, actionable=True),
            node((3,), "label", "在 Notes 中编辑"),
            node((4,), "label", "arbitrary-private-body"),
        ]
        got = summarize(nodes, "note.md", "/fixture/notebook", "/fixture/notebook/note.md")
        self.assertTrue(got["reader_fixture_path_label"])
        self.assertEqual(got["known_reader_statuses"], ["checking-source"])
        self.assertEqual(got["edit_label_count"], 2)
        self.assertFalse(got["edit_labels"][0]["sensitive"])
        self.assertFalse(got["edit_labels"][1]["button"])
        self.assertNotIn("arbitrary-private-body", str(got))

    def test_operation_failure_class_does_not_disclose_error_text(self):
        got = summarize([node((0,), "label", "知识库操作失败：private path"),
                         node((1,), "label", "知识库操作失败：hidden", showing=False)],
                        "note.md", "/fixture", "/fixture/note.md")
        self.assertEqual(got["known_reader_statuses"], ["knowledge-operation-failed"])
        self.assertNotIn("private path", str(got))
        self.assertNotIn("hidden", str(got))

    def test_wrong_process_not_traversed(self):
        class Root:
            def get_process_id(self):
                return 7
        self.assertEqual(snapshot(Root(), 42, "n", "p", "p/n", None, None, None, ()),
                         {"result": "wrong-process"})


class PointerGeometryTests(unittest.TestCase):
    def test_pointer_zero_is_recorded_not_inferred_as_owner(self):
        from restart_handoff_receipt import pointer_sample
        self.assertEqual(pointer_sample("X=353\nY=279\nSCREEN=0\nWINDOW=0\n"),
                         {"x": 353, "y": 279, "screen": 0, "window": 0})
        self.assertEqual(pointer_sample("X=-1\nX=2\nY=7\nWINDOW=bad\nTITLE=private\n"),
                         {"y": 7})

    def test_translated_center_is_independent_of_owner(self):
        from restart_handoff_receipt import geometry_receipt
        from unittest.mock import Mock
        runner = Mock(return_value=Mock(stdout=(
            'xwininfo: Window id: 0x20 "private title"\n'
            '  Absolute upper-left X:  -50\n  Absolute upper-left Y:  20\n'
            '  Width: 960\n  Height: 680\n  Map State: IsViewable\n')))
        pointer = {"x": 303, "y": 299, "screen": 0, "window": 0}
        got = geometry_receipt("32", (353, 279), pointer, runner=runner)
        self.assertEqual(got["translated_root_center_after_input"], [303, 299])
        self.assertTrue(got["center_inside_client"])
        self.assertTrue(got["pointer_matches_translated_center"])
        self.assertEqual(got["pointer"]["window"], 0)
        self.assertNotIn("private title", str(got))
        runner.assert_called_once_with(["xwininfo", "-id", "32"], check=True,
                                       capture_output=True, text=True, timeout=3)
        got = geometry_receipt("32", (960, 0), pointer, runner=runner)
        self.assertFalse(got["center_inside_client"])
        self.assertFalse(got["pointer_matches_translated_center"])

    def test_geometry_unavailable_is_not_a_failed_input_gate(self):
        from restart_handoff_receipt import geometry_receipt
        from unittest.mock import Mock
        import subprocess
        got = geometry_receipt("32", (10, 20), {}, runner=Mock(
            side_effect=subprocess.TimeoutExpired(["xwininfo"], 3)))
        self.assertEqual(got, {"pointer": {}, "error_type": "TimeoutExpired"})

    def test_root_query_refuses_wrong_target_point_or_changed_stack(self):
        from restart_handoff_receipt import verify_root_hit
        root = {"child": 32, "root_point": [403, 299], "client_point": [403, 299]}
        child = {"child": 0, "root_point": [403, 299], "client_point": [353, 279]}
        for samples, ok in [
            ([root, child, root], True),
            ([dict(root, child=33)], False),
            ([None], False),
            ([root, dict(child, client_point=[354, 279]), root], False),
            ([root, child, dict(root, child=33)], False),
            ([root, child, dict(root, root_point=[404, 299])], False),
            ([root, None, root], False),
        ]:
            receipt = {}
            iterator = iter(samples)
            self.assertEqual(verify_root_hit(lambda _: next(iterator), 1, 32,
                                             (353, 279), receipt), ok)
            self.assertTrue("root_hit" in receipt)
