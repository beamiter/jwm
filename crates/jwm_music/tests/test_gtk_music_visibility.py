import unittest
from types import SimpleNamespace
from unittest.mock import patch

from gtk_music_visibility import confirm_search_result, gtk46_target


class Atspi:
    WINDOW_COORDS, STATE_VISIBLE, STATE_SENSITIVE, STATE_ACTIVE, STATE_SHOWING = range(5)
    STATE_FOCUSABLE, STATE_FOCUSED, STATE_SELECTED, STATE_BUSY = range(5, 9)


class Node(list):
    def __init__(self, app, role, name, parent, *states):
        super().__init__()
        self.app, self.role, self.name, self.parent = app, role, name, parent
        self.states = {Atspi.STATE_VISIBLE, Atspi.STATE_SENSITIVE, *states}
        self.bounds = SimpleNamespace(x=10, y=10, width=200, height=32)
        if parent is not None:
            parent.append(self)

    __eq__ = object.__eq__

    childCount = property(len)

    def getApplication(self):
        return self.app

    def getRoleName(self):
        return self.role

    def getState(self):
        return SimpleNamespace(contains=self.states.__contains__)

    def queryComponent(self):
        return SimpleNamespace(getExtents=lambda _: self.bounds)


class VisibilityTests(unittest.TestCase):
    def setUp(self):
        self.app = SimpleNamespace(get_process_id=lambda: 42, get_toolkit_name=lambda: "GTK",
                                   get_toolkit_version=lambda: "4.6.9")
        self.frame = Node(self.app, "frame", "JWM Music", None, Atspi.STATE_ACTIVE, Atspi.STATE_SHOWING)
        self.viewport = Node(self.app, "scroll pane", "", self.frame)
        self.library = Node(self.app, "list", "Library", self.viewport)
        self.row = Node(self.app, "list item", "", self.library, Atspi.STATE_SELECTED, Atspi.STATE_FOCUSABLE)
        self.label = Node(self.app, "label", "Track\nArtist", self.row)

    def confirm(self, focus="77", keyboard=True):
        actions = []

        def run(command, **_):
            if command[1] in ("mousemove", "key"):
                actions.append(command[-1])
                if command[1] == "mousemove" or keyboard and command[-1] == "Tab":
                    self.row.states.add(Atspi.STATE_FOCUSED)
                elif keyboard:
                    self.row.states.discard(Atspi.STATE_FOCUSED)
            return SimpleNamespace(returncode=0, stdout="77" if command[1] == "search" else focus)

        def wait(predicate):
            value = predicate([self.library])
            self.assertTrue(value)
            return value

        with patch("gtk_music_visibility.subprocess.run", side_effect=run):
            confirm_search_result(wait, "Track", 42, Atspi)
        return actions

    def test_showing_needs_no_compatibility_path(self):
        self.label.states.add(Atspi.STATE_SHOWING)
        self.assertEqual(self.confirm(), [])

    def test_old_gtk_requires_native_focus_round_trip(self):
        self.assertEqual(self.confirm(), ["1", "shift+Tab", "Tab"])
        with self.assertRaises(AssertionError):
            self.confirm(keyboard=False)
        with self.assertRaises(AssertionError):
            self.confirm(focus="78")

    def test_popover_must_match_one_owned_visible_surface_and_contain_button(self):
        anchor = Node(self.app, "push button", "GtkMenuButton", self.frame)
        menu = Node(self.app, "filler", "GtkPopover", anchor)
        button = Node(self.app, "push button", "Reset audio effects", menu, Atspi.STATE_FOCUSABLE)
        menu.bounds.x = button.bounds.x = 210

        def target(surfaces, widths):
            def run(command, **_):
                if command[-1] == "^jwm-music$":
                    value = surfaces
                elif command[1] == "getwindowgeometry":
                    value = f"WIDTH={widths[command[-1]]}\nHEIGHT=32\n"
                else:
                    value = "77"
                return SimpleNamespace(returncode=0, stdout=value)

            with patch("gtk_music_visibility.subprocess.run", side_effect=run):
                return gtk46_target(button, 42, Atspi, allow_popover=True)

        self.assertEqual(target("81\n82", {"81": 200, "82": 112}), "77")
        self.assertIsNone(target("81\n82", {"81": 200, "82": 200}))
        self.assertIsNone(target("82", {"82": 112}))
        self.assertIsNone(target("77", {}))
        button.bounds.y += 1
        self.assertIsNone(target("81", {"81": 200}))

    def test_reject_wrong_owner_version_or_state(self):
        for item, field, value in (
            (self.app, "get_process_id", lambda: 41),
            (self.app, "get_toolkit_name", lambda: "Other"),
            (self.app, "get_toolkit_version", lambda: "4.8.1"),
            (self.frame, "name", "Other"),
            (self.frame, "states", self.frame.states - {Atspi.STATE_ACTIVE}),
            (self.viewport.bounds, "height", 31),
            (self.library, "states", self.library.states | {Atspi.STATE_BUSY}),
            (self.row, "states", self.row.states - {Atspi.STATE_SELECTED}),
            (self.label, "name", "Track two\nArtist"),
            (self.label, "states", self.label.states - {Atspi.STATE_VISIBLE}),
            (self.label, "states", self.label.states - {Atspi.STATE_SENSITIVE}),
            (self.label.bounds, "width", 0),
            (self.label, "parent", None),
        ):
            with self.subTest(field=field), patch.object(item, field, value), self.assertRaises(AssertionError):
                self.confirm()
