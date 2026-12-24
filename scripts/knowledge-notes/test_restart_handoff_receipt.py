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

    def test_wrong_process_not_traversed(self):
        class Root:
            def get_process_id(self):
                return 7
        self.assertEqual(snapshot(Root(), 42, "n", "p", "p/n", None, None, None, ()),
                         {"result": "wrong-process"})
