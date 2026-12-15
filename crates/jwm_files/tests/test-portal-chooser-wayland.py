"""Read-only GTK chooser races. Run with /usr/bin/python3 and python3-gi."""
import importlib.util
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from gi.repository import GLib

spec = importlib.util.spec_from_file_location(
    "chooser", Path(__file__).with_name("portal-chooser-native-wayland.py"))
chooser = importlib.util.module_from_spec(spec)
with patch.dict(sys.modules, pyatspi=SimpleNamespace(ROLE_TABLE=1, STATE_SHOWING=2)):
    spec.loader.exec_module(chooser)


def stale_node():
    return GLib.Error('Method "Get" could not be processed as object '
                      '/org/a11y/atspi/accessible/97 does not exist', "atspi_error", 1)


def table_control(*entries):
    class Cell(list):
        def getState(self):
            return SimpleNamespace(contains=lambda state: state == chooser.pyatspi.STATE_SHOWING)

    def cell(row, column):
        entry = entries[row]
        if isinstance(entry, Exception):
            raise entry
        result = Cell()
        result.name = entry
        return result

    table = SimpleNamespace(nRows=len(entries), nColumns=1, getAccessibleAt=cell)
    return SimpleNamespace(queryTable=lambda: table)


class ChooserReadTests(unittest.TestCase):
    def rows(self):
        return chooser.chooser_rows(15, "File Upload", ("alpha", "decoy", "beta"))

    def test_removed_child_during_traversal_restarts_from_desktop(self):
        class Node(list):
            def __init__(self, name, role, *children):
                super().__init__(children)
                self.name = name
                self.getRole = lambda: role
                self.get_process_id = lambda: 15
                self.getState = lambda: SimpleNamespace(contains=lambda state: state == 2)

        class VanishingNode(Node):
            def __iter__(self):
                raise stale_node()

        old = Node("GTK", 0, Node("File Upload", 3, VanishingNode("old", 0)))
        files = Node("Files", 1)
        current = Node("GTK", 0, Node("File Upload", 3, files))
        desktop = Mock(side_effect=[[old], [current]])
        api = SimpleNamespace(Registry=SimpleNamespace(getDesktop=desktop), ROLE_FRAME=3,
                              ROLE_DIALOG=4, ROLE_WINDOW=5, STATE_SHOWING=2)
        with patch.object(chooser, "pyatspi", api):
            node = chooser.wait(lambda: chooser.chooser_control(15, "File Upload", "Files", (1,)),
                                "Files table", atspi=True)
        self.assertIs(node, files)
        self.assertEqual(desktop.call_count, 2)

    def test_new_snapshot_discards_partial_rows_after_folder_change(self):
        obsolete = table_control("beta", stale_node())
        current = table_control("alpha", "decoy", "beta")
        with patch.object(chooser, "chooser_control", side_effect=[obsolete, current]) as control:
            table, rows = chooser.wait(self.rows, "fixture", atspi=True)
        self.assertEqual(control.call_count, 2)
        self.assertIs(table, current.queryTable())
        self.assertEqual(rows, {"alpha": 0, "decoy": 1, "beta": 2})

    def test_missing_decoy_is_not_a_match(self):
        with patch.object(chooser, "chooser_control", return_value=table_control("alpha", "beta")):
            self.assertIsNone(self.rows())

    def test_duplicate_identity_fails_immediately(self):
        duplicate = table_control("alpha", "decoy", "beta", "alpha")
        with patch.object(chooser, "chooser_control", return_value=duplicate) as control:
            with self.assertRaisesRegex(AssertionError, "ambiguous"):
                chooser.wait(self.rows, "fixture", atspi=True)
        control.assert_called_once()

    def test_unrelated_errors_and_non_accessibility_probes_are_not_retried(self):
        for error, enabled in [(GLib.Error("bus closed", "atspi_error", 1), True),
                               (GLib.Error(stale_node().message, "another_domain", 1), True),
                               (stale_node(), False)]:
            read = Mock(side_effect=error)
            with self.assertRaises(GLib.Error):
                chooser.wait(read, "fixture", atspi=enabled)
            read.assert_called_once()

    def test_timeout_keeps_original_error_and_deadline(self):
        error = stale_node()
        read = Mock(side_effect=error)
        with (patch.object(chooser.time, "monotonic", side_effect=[0, 0, 1, 2]),
              patch.object(chooser.time, "sleep"),
              self.assertRaisesRegex(AssertionError, "fixture") as failed):
            chooser.wait(read, "fixture", seconds=2, atspi=True)
        self.assertEqual(read.call_count, 2)
        self.assertIs(failed.exception.__cause__, error)


if __name__ == "__main__":
    unittest.main()
