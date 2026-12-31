#!/usr/bin/env python3
"""The default-selection probe must not synthesize a successful default."""
import unittest

from fixtures.status_bar_selection import check_shell_theme, generated_status_bar, select_shell_theme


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
    def test_theme_fixture_updates_only_global_appearance(self):
        extra = '\n[other]\nui_theme = "paper"\n'
        dark, theme = select_shell_theme(GENERATED + extra, "dark")
        self.assertEqual(theme, "glass-dark")
        self.assertEqual(dark, GENERATED.replace('"glass"', '"glass-dark"') + extra)
        self.assertEqual(select_shell_theme(dark, "light"), (GENERATED + extra, "glass"))
        with self.assertRaises(RuntimeError):
            select_shell_theme(GENERATED.replace("[appearance]", "[other]"), "dark")

    def test_theme_probe_rejects_a_mislabeled_global_or_stale_output(self):
        global_state = {"theme": "glass-dark", "source": "global_default"}
        light = {"snapshot": {"theme": "Light"}}
        dark = {"snapshot": {"theme": "Dark"}}
        outputs = [dark, dark]

        def msg(query):
            return {"get_ui_theme": global_state, "get_desktop_shell": {"outputs": outputs}}[query]

        def wait_for(check, label):
            self.assertTrue(check(), label)

        self.assertEqual(check_shell_theme(msg, wait_for, "glass-dark"), "glass-dark")
        with self.assertRaises(AssertionError):
            check_shell_theme(msg, wait_for, "glass")
        outputs[1] = light
        with self.assertRaises(AssertionError):
            check_shell_theme(msg, wait_for, "glass-dark")
        outputs.clear()
        with self.assertRaises(AssertionError):
            check_shell_theme(msg, wait_for, "glass-dark")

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
