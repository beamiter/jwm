#!/usr/bin/env python3
"""Real move/resize input on an owned private Xvfb display.

Run per backend with JWM_DRAG_TEST_BACKEND=x11rb or xcb. Reuses the
monitor-swap fixture and its JWM_SWAP_TEST_BINARY selection. Requires the
fixture's X11 tools plus xdotool. No compositor or physical-display claim.
"""
import os
import re
import shutil
import subprocess
import time
import unittest

import test_monitor_swap as support


class DragStart(support.MonitorSwap):
    backend = os.environ.get('JWM_DRAG_TEST_BACKEND', 'x11rb')
    compositor = False
    test_all_tags_layouts_windows_focus_and_keyboard_round_trip = None

    def setUp(self):
        self.assertTrue(shutil.which('xdotool'), 'xdotool is required')
        super().setUp()
        self.addCleanup(self.release_input)
        config = (self.path / 'config_home/jwm/config_x11.toml').read_text()
        threshold = re.search(r'(?m)^drag_threshold_px\s*=\s*(\d+)', config)
        self.assertIsNotNone(threshold, 'generated fixture declares its drag threshold')
        self.assertGreater(int(threshold[1]), 2, '1x1 motion must stay inside the fixture threshold')

    def xdo(self, *arguments):
        return subprocess.run(['xdotool', *map(str, arguments)], env=self.env,
                              check=True, capture_output=True, text=True,
                              timeout=5).stdout.strip()

    def release_input(self):
        # Cleanup is limited to the fixture's private DISPLAY, including on
        # assertion failure while a synthetic button/modifier is still held.
        subprocess.run(['xdotool', 'mouseup', '1', 'mouseup', '3', 'keyup', 'Alt_L'],
                       env=self.env, check=False, capture_output=True, timeout=5)

    def geometry(self, window):
        fields = dict(line.split('=', 1) for line in self.xdo(
            'getwindowgeometry', '--shell', self.native_windows[window]).splitlines())
        return tuple(int(fields[key]) for key in ('X', 'Y', 'WIDTH', 'HEIGHT'))

    def prepare_window(self, title, *, floating=True):
        self.xdo('mousemove', 0, 0)
        self.command('focus_monitor_direction', {'direction': 'left'})
        left = min(self.query('get_monitors'), key=lambda monitor: monitor['x'])['num']
        self.wait(lambda: any(m['num'] == left and m['focused']
                              for m in self.query('get_monitors')))
        window = self.new_window(title, 120)
        self.command('focus_window', window)
        self.wait(lambda: self.focused_window() == window)
        if self.windows()[window]['is_floating'] != floating:
            self.command('togglefloating')
        self.wait(lambda: self.windows()[window]['is_floating'] == floating)
        if floating:
            native = self.native_windows[window]
            # A bare X11 client supplies no resize increments or content minimum.
            self.xdo('windowsize', '--sync', native, 330, 225)
            self.xdo('windowmove', '--sync', native, 210, 120)
            self.wait(lambda: self.geometry(window)[2:] == (330, 225))
        time.sleep(.15)
        return window, left

    def assert_owner(self, window, monitor):
        self.assertEqual(self.focused_window(), window)
        self.assertEqual(self.windows()[window]['monitor'], monitor)

    def test_move_resize_and_release_preserve_live_geometry(self):
        window, left = self.prepare_window('JWM native drag fixture')
        for button, operation in [('1', 'move'), ('3', 'resize')]:
            with self.subTest(backend=self.backend, operation=operation):
                x, y, width, height = self.geometry(window)
                sx, sy = x + width * 3 // 4, y + height * 3 // 4
                expected = ((x + 55, y + 35, width, height) if operation == 'move'
                            else (x, y, width + 55, height + 35))
                try:
                    self.xdo('mousemove', sx, sy, 'keydown', 'Alt_L', 'mousedown', button,
                             'sleep', '.10')
                    for step in range(1, 6):
                        self.xdo('mousemove', sx + step * 11, sy + step * 7,
                                 'sleep', '.03')
                finally:
                    self.release_input()
                self.wait(lambda: self.geometry(window) == expected)
                self.assert_owner(window, left)
                # Motion after button release must not continue the interaction.
                self.xdo('mousemove', sx + 73, sy + 48)
                time.sleep(.15)
                self.assertEqual(self.geometry(window), expected)
                print(f'{self.backend} {operation}: exact geometry {expected}; released', flush=True)

    def test_single_threshold_crossing_motion_then_immediate_release(self):
        window, left = self.prepare_window('JWM single-motion drag fixture')
        for button, operation in [('1', 'move'), ('3', 'resize')]:
            with self.subTest(backend=self.backend, operation=operation):
                x, y, width, height = self.geometry(window)
                sx, sy = x + width * 3 // 4, y + height * 3 // 4
                expected = ((x + 55, y + 35, width, height) if operation == 'move'
                            else (x, y, width + 55, height + 35))
                try:
                    # Only one held-button Motion. Release immediately after it,
                    # with no second motion or delay to activate/correct the drag.
                    self.xdo('mousemove', sx, sy, 'keydown', 'Alt_L', 'mousedown', button,
                             'sleep', '.10', 'mousemove', sx + 55, sy + 35,
                             'mouseup', button, 'keyup', 'Alt_L')
                finally:
                    self.release_input()
                self.wait(lambda: self.geometry(window) == expected)
                self.assert_owner(window, left)
                time.sleep(.12)
                self.assertEqual(self.geometry(window), expected)
                print(f'{self.backend} single-motion {operation}: exact {expected}', flush=True)

    def test_below_threshold_motion_never_activates_move_or_resize(self):
        for floating in (False, True):
            window, left = self.prepare_window(
                f'JWM below-threshold fixture {floating}', floating=floating)
            for button, operation in [('1', 'move'), ('3', 'resize')]:
                with self.subTest(backend=self.backend, floating=floating, operation=operation):
                    before = {key: self.geometry(key) for key in self.native_windows}
                    profiles = self.profiles()
                    x, y, width, height = before[window]
                    sx, sy = x + width * 3 // 4, y + height * 3 // 4
                    try:
                        self.xdo('mousemove', sx, sy, 'keydown', 'Alt_L', 'mousedown', button,
                                 'sleep', '.10', 'mousemove', sx + 1, sy + 1)
                        deadline = time.monotonic() + .15
                        while time.monotonic() < deadline:
                            self.assertEqual({key: self.geometry(key) for key in before}, before)
                            self.assertEqual(self.windows()[window]['is_floating'], floating)
                            self.assertEqual(self.profiles(), profiles)
                            time.sleep(.02)
                    finally:
                        self.release_input()
                    # Releasing an armed-but-inactive drag also releases its grab.
                    self.xdo('mousemove', sx + 18, sy + 13)
                    time.sleep(.12)
                    self.assertEqual({key: self.geometry(key) for key in before}, before)
                    self.assertEqual(self.windows()[window]['is_floating'], floating)
                    self.assertEqual(self.profiles(), profiles)
                    self.assert_owner(window, left)

    def tearDown(self):
        # Preserve a failed test's original diagnostic instead of masking it.
        if self.wm.poll() is None:
            self.release_input()
            self.command('quit')
            self.wm.wait(timeout=5)
            self.assertEqual(self.wm.returncode, 0)


if __name__ == '__main__':
    unittest.main(defaultTest='DragStart')
