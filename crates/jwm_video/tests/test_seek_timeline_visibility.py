"""Reject hidden or unrelated GTK 4.6 controls in the timeline drivers."""
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from timeline_visibility import timeline_showing


class Atspi:
    STATE_ACTIVE, STATE_VISIBLE, STATE_SENSITIVE, STATE_FOCUSABLE, STATE_SHOWING = range(5)
    WINDOW_COORDS = 1


class Node:
    def __init__(self, app, parent, role, name, *extra):
        self.name, self.parent = name, parent
        self.states = {Atspi.STATE_VISIBLE, Atspi.STATE_SENSITIVE, *extra}
        self.bounds = SimpleNamespace(x=1, y=2, width=180, height=100)
        self.getState = lambda: SimpleNamespace(contains=self.states.__contains__)
        self.getRoleName = lambda: role
        self.getApplication = lambda: app
        self.queryComponent = lambda: SimpleNamespace(getExtents=lambda coords: self.bounds)


class TimelineVisibilityTests(unittest.TestCase):
    def setUp(self):
        self.app = SimpleNamespace(get_process_id=lambda: 42, get_toolkit_name=lambda: "GTK",
                                   get_toolkit_version=lambda: "4.6.9")
        self.frame = Node(self.app, None, "frame", "JWM Video", Atspi.STATE_ACTIVE, Atspi.STATE_SHOWING)
        self.scale = Node(self.app, self.frame, "slider", "Playback position", Atspi.STATE_FOCUSABLE)
        self.menu = Node(self.app, self.scale, "filler", "GtkPopover")
        self.label = Node(self.app, self.menu, "label", "Preview 00:03.1")

    def showing(self, node):
        return timeline_showing(node, self.scale, 42, "11", Atspi)

    def test_strict_showing_path_needs_no_window_query(self):
        with patch("timeline_visibility._x11") as run:
            for node in self.scale, self.label:
                node.states.add(Atspi.STATE_SHOWING)
                self.assertTrue(self.showing(node))
            run.assert_not_called()

    def test_mapped_legacy_scale_requires_window_ownership_and_focus(self):
        with patch("timeline_visibility._x11") as run:
            run.return_value = ["11"]
            self.assertTrue(self.showing(self.scale))
            run.assert_any_call("search", "--all", "--onlyvisible", "--pid", "42",
                                "--name", "^JWM Video$")
            for owned, focus in [(["12"], ["11"]), (["11"], ["12"]), (["11", "15"], ["11"])]:
                run.side_effect = [owned, focus]
                self.assertFalse(self.showing(self.scale))

    def test_visible_caption_requires_one_matching_owned_popup(self):
        size = ["WIDTH=180", "HEIGHT=100"]
        with patch("timeline_visibility._x11") as run:
            run.side_effect = [["11"], ["11"], ["15", "16"], ["WIDTH=30", "HEIGHT=30"], size]
            self.assertTrue(self.showing(self.label))
            run.assert_any_call("search", "--all", "--onlyvisible", "--pid", "42",
                                "--name", "^jwm-video$")
            for surfaces in [[[]], [["15"], ["WIDTH=180", "HEIGHT=101"]],
                             [["15", "16"], size, size], [["11"]]]:
                run.side_effect = [["11"], ["11"], *surfaces]
                self.assertFalse(self.showing(self.label))

    def test_geometry_does_not_establish_widget_visibility(self):
        with patch("timeline_visibility._x11") as run:
            for node, state in [(self.frame, Atspi.STATE_ACTIVE), (self.frame, Atspi.STATE_SHOWING),
                                (self.scale, Atspi.STATE_FOCUSABLE), (self.menu, Atspi.STATE_VISIBLE),
                                (self.label, Atspi.STATE_SENSITIVE)]:
                node.states.remove(state)
                self.assertFalse(self.showing(self.label))
                node.states.add(state)
            for obj, key, value in [
                (self.app, "get_toolkit_version", lambda: "4.16.9"),
                (self.app, "get_toolkit_name", lambda: "Other"),
                (self.app, "get_process_id", lambda: 41),
                (self.menu, "parent", self.frame),
                (self.menu, "name", "GtkTooltip"),
                (self.label.bounds, "width", 0),
                (self.label.bounds, "x", 3),
                (self.scale.bounds, "height", 0),
                (self.scale, "name", "Volume"),
            ]:
                with patch.object(obj, key, value):
                    self.assertFalse(self.showing(self.label))
            run.assert_not_called()
