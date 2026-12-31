"""Guard the GTK 4.6 combo and popup exception without a display."""
import ast
from pathlib import Path
from types import SimpleNamespace
import unittest


SOURCE = Path(__file__).with_name("gtk-palette.py")
FUNCTION = next(n for n in ast.parse(SOURCE.read_text()).body
                if isinstance(n, ast.FunctionDef) and n.name == "gtk46_subtitle_focus")
exec(compile(ast.Module(body=[FUNCTION], type_ignores=[]), str(SOURCE), "exec"))
ATSPI = SimpleNamespace(STATE_FOCUSED="focused", STATE_VISIBLE="visible",
                        STATE_SENSITIVE="sensitive", ROLE_PUSH_BUTTON="push",
                        ROLE_COMBO_BOX="combo")


class PaletteFocusTests(unittest.TestCase):
    def setUp(self):
        self.app = SimpleNamespace(get_toolkit_name=lambda: "GTK",
                                   get_toolkit_version=lambda: "4.6.9")
        self.combo = SimpleNamespace(name="Subtitle track", getRole=lambda: "combo",
                                     getState=lambda: SimpleNamespace(contains=lambda _: True))
        self.flags = {"focused", "visible", "sensitive"}
        self.node = SimpleNamespace(name="GtkToggleButton", getRole=lambda: "push",
                                    parent=self.combo, getApplication=lambda: self.app,
                                    getState=lambda: SimpleNamespace(contains=self.flags.__contains__))

    def test_focus_moves_between_selector_and_its_own_popup(self):
        self.assertTrue(gtk46_subtitle_focus([self.node], ATSPI, False))
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, True))
        self.node.parent = SimpleNamespace(name="GtkTreePopover", getRole=lambda: "panel",
                                           parent=self.combo)
        self.assertTrue(gtk46_subtitle_focus([self.node], ATSPI, True))
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, False))
        self.combo.name = "Audio track"
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, True))

    def test_other_controls_and_other_gtk_versions_never_match(self):
        self.node.name = "Load subtitles…"
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, False))
        self.node.name = "GtkToggleButton"
        self.app.get_toolkit_version = lambda: "4.16.1"
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, False))

    def test_disabled_hidden_unfocused_or_detached_nodes_never_match(self):
        for flag in tuple(self.flags):
            self.flags.remove(flag)
            self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, False), flag)
            self.flags.add(flag)
        self.node.parent = self.node
        self.assertFalse(gtk46_subtitle_focus([self.node], ATSPI, False))


if __name__ == "__main__":
    unittest.main()
