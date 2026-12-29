#!/usr/bin/env python3
"""Real directional focus on private Xvfb, using built JWM and jwm-tool.

Run once per backend with JWM_DIRECTION_TEST_BACKEND=x11rb or xcb.
JWM_SWAP_TEST_BINARY selects JWM, as in the reused monitor-swap fixture.
JWM_DIRECTION_TEST_TOOL defaults to jwm-tool beside that binary.
Requires Xvfb, xrandr, dbus-run-session, xterm, xdotool, libX11 and libXtst.
The fixture provides isolated XDG directories, its own DISPLAY and cleanup.
"""
import json
import os
from pathlib import Path
import subprocess
import time
import unittest

import test_monitor_swap as support


class DirectionalFocus(support.MonitorSwap):
    backend = os.environ.get('JWM_DIRECTION_TEST_BACKEND', 'x11rb')
    compositor = False
    # Reuse the private fixture, without inheriting its independent swap test.
    test_all_tags_layouts_windows_focus_and_keyboard_round_trip = None

    def setUp(self):
        super().setUp()
        self.tool = Path(os.environ.get(
            'JWM_DIRECTION_TEST_TOOL', self.binary.with_name('jwm-tool')))
        self.assertTrue(self.tool.is_file(), f'build jwm-tool first: {self.tool}')

    def xdo(self, *args):
        return subprocess.run(['xdotool', *args], env=self.env, check=True,
                              capture_output=True, text=True, timeout=5).stdout.strip()

    def terminal(self, title, x=100):
        process = subprocess.Popen([
            'xterm', '-T', title, '-name', 'jwm-direction-test',
            '-geometry', f'40x10+{x}+120', '-e', '/bin/sleep', '300'],
            env=self.env, stdout=self.log, stderr=self.log, start_new_session=True)
        self.addCleanup(self.stop, process, True)
        self.wait(lambda: any(w['name'] == title for w in self.query('get_windows')))
        window = next(w['id'] for w in self.query('get_windows') if w['name'] == title)
        native = self.xdo('search', '--sync', '--onlyvisible', '--pid', str(process.pid),
                          '--name', '^' + title + '$').splitlines()
        self.assertEqual(len(native), 1, native)
        self.native_windows[window] = int(native[0])
        return window

    def geometry(self, window):
        values = dict(line.split('=', 1) for line in self.xdo(
            'getwindowgeometry', '--shell', str(self.native_windows[window])).splitlines())
        return tuple(int(values[key]) for key in ['X', 'Y', 'WIDTH', 'HEIGHT'])

    def focused_window(self):
        # xterm may focus its VT child. xdotool resolves the server's actual
        # input focus to its WM_CLASS owner, which is the managed client.
        native = int(self.xdo('getwindowfocus'))
        return next((window for window, xid in self.native_windows.items()
                     if xid == native), None)

    def focus(self, window):
        self.command('focus_window', window)
        self.wait(lambda: self.focused_window() == window)

    def assert_focus(self, expected):
        self.wait(lambda: self.focused_window() == expected)
        # A no-op boundary must remain a no-op after queued XTEST events run.
        deadline = time.monotonic() + .12
        while time.monotonic() < deadline:
            self.assertEqual(self.focused_window(), expected, self.windows())
            time.sleep(.02)
        self.assertEqual([m['num'] for m in self.query('get_monitors') if m['focused']],
                         [self.left])

    def direction(self, transport, direction, *, action='focus_direction'):
        if transport == 'keyboard':
            prefix = {
                'focus_direction': 'Super_L+',
                'swap_direction': 'Super_L+Shift_L+',
                'focus_monitor_direction': 'Super_L+Control_L+',
                'send_monitor_direction': 'Super_L+Control_L+Shift_L+',
            }[action]
            self.xdo('key', '--clearmodifiers', prefix + direction.capitalize())
        else:
            reply = subprocess.run([
                str(self.tool), 'msg', action, '--args',
                json.dumps({'direction': direction})], env=self.env,
                capture_output=True, text=True, timeout=5)
            self.assertEqual(reply.returncode, 0, reply.stdout + reply.stderr)
            self.assertTrue(json.loads(reply.stdout)['success'], reply.stdout)

    def cases(self, cases):
        for transport in ['keyboard', 'ipc']:
            for origin, direction, target in cases:
                with self.subTest(backend=self.backend, transport=transport,
                                  origin=origin, direction=direction, target=target):
                    self.focus(origin)
                    self.direction(transport, direction)
                    self.assert_focus(target)

    def columns(self):
        return next(m['columns'] for m in self.query('get_scrolling')['monitors']
                    if m['monitor'] == self.left)

    def test_restore_snap(self):
        self.left = min(self.query('get_monitors'), key=lambda m: m['x'])['num']
        self.xdo('mousemove', '0', '0')
        self.command('focus_monitor_direction', {'direction': 'left'})
        w = self.terminal('Restore snap')
        self.focus(w)
        if not self.windows()[w]['is_floating']:
            self.command('togglefloating')
        self.wait(lambda: self.windows()[w]['is_floating'])
        native = str(self.native_windows[w])
        # Ask xterm for complete cells so the baseline respects its own
        # WM_NORMAL_HINTS before JWM applies those hints during restoration.
        self.xdo('windowsize', '--usehints', native, '54', '17')
        self.xdo('windowmove', native, '210', '120')
        self.wait(lambda: self.geometry(w)[:2] == (210, 120))
        before = self.geometry(w)
        self.xdo('key', 'alt+shift+Left')
        self.wait(lambda: self.geometry(w)[0] < 50)
        self.xdo('key', 'alt+shift+Right')
        self.wait(lambda: self.geometry(w)[0] >= 450)
        self.xdo('key', 'alt+shift+Down')
        self.wait(lambda: self.geometry(w) == before)
        self.command('snap_window', {'direction': 'center-third'})
        self.wait(lambda: self.geometry(w)[0] >= 300)
        self.command('restore_snap')
        self.wait(lambda: self.geometry(w) == before)
        self.xdo('key', 'alt+shift+Up')
        self.wait(lambda: self.geometry(w)[2] > 800)
        self.xdo('key', 'alt+shift+Down')
        self.wait(lambda: self.geometry(w) == before)
        # Drop at a live screen edge. The return point is the rectangle
        # before the drag, not the last pointer sample by the edge.
        self.xdo('mousemove', '300', '200', 'keydown', 'Alt_L', 'mousedown', '1',
                 'sleep', '.08', 'mousemove', '245', '210', 'sleep', '.08',
                 'mousemove', '2', '280', 'sleep', '.10', 'mouseup', '1', 'keyup', 'Alt_L')
        self.wait(lambda: self.geometry(w)[0] < 50 and self.geometry(w)[2] > 400)
        self.command('restore_snap')
        self.wait(lambda: self.geometry(w) == before)
        self.assert_focus(w)

        # A snap on the other monitor must return to the same relative
        # position there, even when the monitor transfer changes focus.
        right = max(self.query('get_monitors'), key=lambda m: m['x'])
        self.xdo('mousemove', '300', '200', 'keydown', 'Alt_L', 'mousedown', '1',
                 'sleep', '.08', 'mousemove', '370', '208', 'sleep', '.08',
                 'mousemove', '1917', '280', 'sleep', '.10', 'mouseup', '1', 'keyup', 'Alt_L')
        self.wait(lambda: self.windows()[w]['monitor'] == right['num']
                  and self.geometry(w)[0] >= 1400)
        self.focus(w)
        self.command('restore_snap')
        self.wait(lambda: self.geometry(w) == (right['x'] + before[0], *before[1:]))
        self.assertEqual(self.windows()[w]['monitor'], right['num'])

    def test_physical_monitor_focus_and_send(self):
        screens = sorted(self.query('get_monitors'), key=lambda m: m['x'])
        self.left, right = [m['num'] for m in screens]

        def active():
            return next(m['num'] for m in self.query('get_monitors') if m['focused'])

        # The pointer crossing can itself change focus. A physical Left
        # request remains on the left monitor even if it arrived first.
        self.xdo('mousemove', '0', '0')
        self.command('focus_monitor_direction', {'direction': 'left'})
        self.wait(lambda: active() == self.left)
        self.command('view', {'tag': 1})
        anchor = self.terminal('Monitor anchor')
        moving = self.terminal('Monitor moving')
        self.command('focusmon', {'value': 1})
        self.command('view', {'tag': 4})
        self.wait(lambda: next(m['active_tags'] for m in self.query('get_monitors')
                               if m['num'] == right) == 4)

        for transport in ['keyboard', 'ipc']:
            # Start empty, then send the selected window without following it.
            self.direction(transport, 'left', action='focus_monitor_direction')
            self.wait(lambda: active() == self.left)
            self.focus(moving)
            self.direction(transport, 'left', action='send_monitor_direction')
            self.assert_focus(moving)
            self.direction(transport, 'right', action='send_monitor_direction')
            self.wait(lambda: self.windows()[moving]['monitor'] == right)
            self.assert_focus(anchor)
            self.assertEqual(self.windows()[moving]['tags'], 4)
            self.direction(transport, 'right', action='focus_monitor_direction')
            self.wait(lambda: active() == right and self.focused_window() == moving)
            self.direction(transport, 'right', action='focus_monitor_direction')
            self.direction(transport, 'left', action='send_monitor_direction')
            self.wait(lambda: self.windows()[moving]['monitor'] == self.left)
            self.assertEqual(self.windows()[moving]['tags'], 1)
            self.assertEqual(active(), right)
            self.assertEqual([m['active_tags'] for m in sorted(
                self.query('get_monitors'), key=lambda m: m['x'])], [1, 4])

    def test_grid_directions_boundaries_scope_and_existing_scrolling_navigation(self):
        monitors = sorted(self.query('get_monitors'), key=lambda m: m['x'])
        self.left = monitors[0]['num']
        if not monitors[0]['focused']:
            self.command('focusmon', {'value': -1})
        self.command('view', {'tag': 1})
        self.command('setlayout', {'layout': 'grid'})
        windows = [self.terminal('Directional ' + name) for name in ['A', 'B', 'C', 'D']]
        self.command('view', {'tag': 2})
        inactive = self.terminal('Directional inactive')
        self.command('view', {'tag': 1})
        self.command('focusmon', {'value': 1})
        foreign = self.terminal('Directional foreign', 1100)
        self.focus(windows[0])
        # Keep pointer motion away from application surfaces throughout focus checks.
        self.xdo('mousemove', '--sync', '0', '0')
        self.focus(windows[0])
        self.command('setlayout', {'layout': 'grid'})
        self.wait(lambda: len({self.geometry(w)[1] for w in windows}) == 2)
        geometry = {w: self.geometry(w) for w in windows}
        rows = sorted(windows, key=lambda w: (geometry[w][1], geometry[w][0]))
        top_left, top_right, bottom_left, bottom_right = rows
        self.assertEqual(geometry[top_left][1], geometry[top_right][1])
        self.assertEqual(geometry[bottom_left][1], geometry[bottom_right][1])
        self.assertLess(geometry[top_left][0], geometry[top_right][0])
        self.assertLess(geometry[bottom_left][0], geometry[bottom_right][0])
        self.cases([
            (top_left, 'right', top_right), (top_right, 'left', top_left),
            (bottom_left, 'right', bottom_right), (bottom_right, 'left', bottom_left),
            (top_left, 'down', bottom_left), (bottom_left, 'up', top_left),
            (top_right, 'down', bottom_right), (bottom_right, 'up', top_right),
            (top_left, 'left', top_left), (bottom_left, 'left', bottom_left),
            (top_right, 'right', top_right), (bottom_right, 'right', bottom_right),
            (top_left, 'up', top_left), (top_right, 'up', top_right),
            (bottom_left, 'down', bottom_left), (bottom_right, 'down', bottom_right),
        ])
        self.assertEqual({w: self.geometry(w) for w in windows}, geometry)
        # Exchange physical slots in both axes without moving input focus.
        for transport in ['keyboard', 'ipc']:
            self.focus(top_left)
            for direction, peer, back in [('right', top_right, 'left'),
                                          ('down', bottom_left, 'up')]:
                exchanged = {**geometry, top_left: geometry[peer], peer: geometry[top_left]}
                self.direction(transport, direction, action='swap_direction')
                self.wait(lambda: {w: self.geometry(w) for w in windows} == exchanged)
                self.assert_focus(top_left)
                self.direction(transport, direction, action='swap_direction')
                self.assert_focus(top_left)
                self.assertEqual({w: self.geometry(w) for w in windows}, exchanged)
                self.direction(transport, back, action='swap_direction')
                self.wait(lambda: {w: self.geometry(w) for w in windows} == geometry)
                self.assert_focus(top_left)
        state = self.windows()
        self.assertNotEqual(state[inactive]['tags'], state[top_left]['tags'])
        self.assertNotEqual(state[foreign]['monitor'], self.left)
        self.focus(top_left)
        self.xdo('key', '--clearmodifiers', 'alt+j')
        self.wait(lambda: self.focused_window() in windows and self.focused_window() != top_left)
        self.xdo('key', '--clearmodifiers', 'alt+k')
        self.assert_focus(top_left)

        self.command('setlayout', {'layout': 'scrolling'})
        self.wait(lambda: len(self.columns()) == 4)
        columns = [column['windows'][0]['id'] for column in self.columns()]
        self.assertEqual(set(columns), set(windows))
        self.cases([
            (columns[1], 'left', columns[0]), (columns[1], 'right', columns[2]),
            (columns[0], 'left', columns[0]), (columns[-1], 'right', columns[-1]),
            (columns[1], 'up', columns[1]), (columns[1], 'down', columns[1]),
        ])
        self.focus(columns[1])
        self.xdo('key', '--clearmodifiers', 'alt+Left')
        self.assert_focus(columns[0])
        self.xdo('key', '--clearmodifiers', 'alt+Right')
        self.assert_focus(columns[1])
        self.command('scrolling_consume', {'value': -1})
        self.wait(lambda: len(self.columns()[0]['windows']) == 2)
        first, second = [w['id'] for w in self.columns()[0]['windows']]
        def strip():
            return [[w['id'] for w in column['windows']] for column in self.columns()]
        original = strip()
        for transport in ['keyboard', 'ipc']:
            self.focus(first)
            self.direction(transport, 'down', action='swap_direction')
            self.wait(lambda: strip() == [[second, first], *original[1:]])
            self.assert_focus(first)
            self.direction(transport, 'up', action='swap_direction')
            self.wait(lambda: strip() == original)
            self.direction(transport, 'right', action='swap_direction')
            self.wait(lambda: strip() == [[original[1][0], second], [first], *original[2:]])
            self.assert_focus(first)
            self.direction(transport, 'left', action='swap_direction')
            self.wait(lambda: strip() == original)
            self.assert_focus(first)
        self.cases([
            (first, 'down', second), (second, 'up', first),
            (first, 'up', first), (second, 'down', second),
        ])
        self.focus(first)
        self.xdo('key', '--clearmodifiers', 'alt+j')
        self.assert_focus(second)
        self.xdo('key', '--clearmodifiers', 'alt+k')
        self.assert_focus(first)
        self.command('quit')
        self.wm.wait(5)
        self.assertEqual(self.wm.returncode, 0)
        print(json.dumps({'backend': self.backend, 'grid_geometry': geometry,
                          'direction_transports': ['Super+arrow', 'jwm-tool'],
                          'swap_transports': ['Super+Shift+arrow', 'jwm-tool'],
                          'scrolling': 'columns and rows', 'legacy_alt_navigation': 'passed'},
                         sort_keys=True))


if __name__ == '__main__':
    unittest.main()
