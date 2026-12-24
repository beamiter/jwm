#!/usr/bin/env python3
"""The default-selection probe must not synthesize a successful default."""
import unittest

from fixtures.status_bar_selection import generated_status_bar


GENERATED = '''[appearance]
ui_theme = "glass"

[status_bar]
name = "winit_softbuffer_bar"
show_bar = true
position = "top"
layout = "single"
monitors = []

[desktop_shell]
enabled = true
'''


class GeneratedStatusBarTest(unittest.TestCase):
    def test_valid_default_and_unrelated_fixture_changes(self):
        before = generated_status_bar(GENERATED, "winit_softbuffer_bar")
        altered = GENERATED.replace('ui_theme = "glass"', 'ui_theme = "glass-dark"')
        self.assertEqual(generated_status_bar(altered, "winit_softbuffer_bar"), before)
        self.assertEqual(before["monitors"], [])

    def test_reject_wrong_or_incomplete_generated_selection(self):
        for old, new in [
            ('name = "winit_softbuffer_bar"', 'name = "relm_bar"'),
            ('name = "winit_softbuffer_bar"', ''),
            ('show_bar = true', 'show_bar = false'),
            ('show_bar = true', 'show_bar = 1'),
            ('position = "top"', 'position = "left"'),
            ('layout = "single"', 'layout = "four-edge"'),
        ]:
            with self.subTest(old=old, new=new), self.assertRaises(AssertionError):
                generated_status_bar(GENERATED.replace(old, new), "winit_softbuffer_bar")

    def test_other_fields_are_not_erased(self):
        original = generated_status_bar(GENERATED, "winit_softbuffer_bar")
        changed = generated_status_bar(GENERATED.replace('monitors = []', 'monitors = [{id = 2}]'), "winit_softbuffer_bar")
        self.assertNotEqual(original, changed)


if __name__ == "__main__":
    unittest.main()
