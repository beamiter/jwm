#!/usr/bin/env python3
"""Real mpv/Lua/X11 interaction regression on a private Xvfb (no sound output).
Requires mpv, ffmpeg, Xvfb and libX11/libXtst. Never uses the user's display.
"""
import ctypes
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]


class PlayerUI(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix='jwm-ui-test-')
        self.addCleanup(self.directory.cleanup)
        self.path = Path(self.directory.name)
        self.log = open(self.path / 'mpv.log', 'w+')
        self.addCleanup(self.log.close)
        self.xvfb = subprocess.Popen(['Xvfb', '-displayfd', '1', '-screen', '0', '960x600x24', '-nolisten', 'tcp'],
                                     stdout=subprocess.PIPE, stderr=self.log)
        self.addCleanup(self.stop, self.xvfb)
        display_number = self.xvfb.stdout.readline().decode().strip()
        self.assertTrue(display_number.isdecimal(), 'Private Xvfb did not start')
        display = ':' + display_number
        self.display_name = display
        self.xvfb.stdout.close()
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                        'color=c=0x14242e:s=640x360:r=24:d=30', '-c:v', 'mpeg4',
                        str(self.path / 'one.mp4')], check=True)
        (self.path / 'one.srt').write_text('1\n00:00:00,000 --> 00:00:29,000\nJWM subtitle test\n')
        self.chooser_bin = self.path / 'bin'
        self.chooser_bin.mkdir()
        self.mpv = subprocess.Popen([
            'mpv', '--no-config', '--no-terminal', '--ao=null', '--vo=x11',
            '--idle=yes', '--force-window=yes', '--geometry=960x600+0+0', '--keepaspect-window=no', '--border=no',
            '--load-scripts=no', '--osc=no', '--osd-bar=no', '--hwdec=auto-safe', '--sub-auto=fuzzy',
            '--script=' + str(ROOT / 'bridge/src/player/ui.lua'),
            '--log-file=' + str(self.path / 'mpv-detail.log'),
            '--input-ipc-server=' + str(self.path / 'ipc'), str(self.path / 'one.mp4'),
            str(self.path / 'one.mp4')], env={**os.environ, 'DISPLAY': display,
                'PATH': str(self.chooser_bin) + os.pathsep + os.environ['PATH']},
            stdout=self.log, stderr=self.log)
        self.addCleanup(self.stop, self.mpv)
        self.sock = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.sock.close)
        self.sock.settimeout(3)
        deadline = time.monotonic() + 5
        while True:
            try:
                self.sock.connect(str(self.path / 'ipc'))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                if time.monotonic() > deadline:
                    self.fail('mpv did not start')
                time.sleep(.02)
        self.reader = self.sock.makefile('rb')
        self.addCleanup(self.reader.close)
        self.serial = 0
        self.wait('duration', lambda value: value is not None)
        self.wait('track-list', lambda value: any(t['type'] == 'sub' for t in value or []))
        self.xlib = ctypes.CDLL('libX11.so.6')
        self.xtest = ctypes.CDLL('libXtst.so.6')
        self.xlib.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.xlib.XOpenDisplay.restype = ctypes.c_void_p
        self.xlib.XFlush.argtypes = [ctypes.c_void_p]
        self.xlib.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.xtest.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtest.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.display = self.xlib.XOpenDisplay(display.encode())
        self.assertTrue(self.display)
        self.addCleanup(self.xlib.XCloseDisplay, self.display)
        time.sleep(.3)

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(3)

    def command(self, *args):
        self.serial += 1
        self.sock.sendall(json.dumps({'command': args, 'request_id': self.serial}).encode() + b'\n')
        while True:
            line = self.reader.readline()
            self.assertTrue(line, 'mpv IPC disconnected')
            reply = json.loads(line)
            if reply.get('request_id') == self.serial:
                self.assertEqual(reply.get('error'), 'success', reply)
                return reply.get('data')

    def wait(self, prop, predicate):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            try:
                value = self.command('get_property', prop)
            except AssertionError:
                value = None
            if predicate(value):
                return value
            time.sleep(.05)
        self.fail(f'{prop} did not reach expected state: {value}')

    def click(self, x, y):
        self.xtest.XTestFakeMotionEvent(self.display, -1, x, y, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.15)
        for down in (1, 0):
            self.xtest.XTestFakeButtonEvent(self.display, 1, down, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.15)

    def drag(self, x, y, end_x, end_y):
        self.xtest.XTestFakeMotionEvent(self.display, -1, x, y, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.1)
        self.xtest.XTestFakeButtonEvent(self.display, 1, 1, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.1)
        self.xtest.XTestFakeMotionEvent(self.display, -1, end_x, end_y, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.1)
        self.xtest.XTestFakeButtonEvent(self.display, 1, 0, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.1)

    def assert_lua_healthy(self):
        log = (self.path / 'mpv-detail.log').read_text()
        self.assertNotIn('Lua error', log)
        self.assertNotIn('stack traceback', log)

    def move_pointer(self, x, y):
        self.xtest.XTestFakeMotionEvent(self.display, -1, x, y, 0)
        self.xlib.XFlush(self.display)
        time.sleep(.1)

    def bar_ink(self):
        # The generated video is dark and subtitles are disabled in the
        # visibility test. Bright pixels in these strips belong to the UI.
        # Clear transient OSD feedback before sampling the real framebuffer.
        self.command('show-text', '', 0)
        pixels = subprocess.check_output([
            'ffmpeg', '-v', 'error', '-f', 'x11grab', '-draw_mouse', '0',
            '-video_size', '960x600', '-i', self.display_name, '-frames:v', '1',
            '-pix_fmt', 'rgb24', '-f', 'rawvideo', '-'])
        self.assertEqual(len(pixels), 960 * 600 * 3)
        result = {}
        for bar, start, end in [('top', 0, 55), ('bottom', 540, 600)]:
            strip = pixels[start * 960 * 3:end * 960 * 3]
            result[bar] = sum(max(strip[i:i + 3]) > 100 for i in range(0, len(strip), 3))
        return result

    def test_bar_auto_hide_edges_manual_hide_and_restore(self):
        self.command('set_property', 'sub-visibility', False)
        self.command('set_property', 'pause', False)
        self.move_pointer(400, 250)
        time.sleep(3.4)
        self.assertEqual(self.bar_ink(), {'top': 0, 'bottom': 0})
        self.move_pointer(100, 20)
        ink = self.bar_ink()
        self.assertGreater(ink['top'], 100)
        self.assertEqual(ink['bottom'], 0)
        time.sleep(3.4)
        self.assertGreater(self.bar_ink()['top'], 100, 'hover pins the header')
        self.move_pointer(135, 568)
        self.assertGreater(self.bar_ink()['bottom'], 100)
        self.command('set_property', 'pause', True)
        self.command('keypress', 'h')
        self.click(34, 568)  # Hidden transport must not receive the click
        self.assertTrue(self.command('get_property', 'pause'))
        self.assertEqual(self.bar_ink(), {'top': 0, 'bottom': 0})
        self.command('keypress', 'h')
        self.assertTrue(all(value > 100 for value in self.bar_ink().values()))
        self.click(34, 568)
        self.wait('pause', lambda value: value is False)
        self.command('keypress', 'Ctrl+h')  # Auto -> Always
        self.move_pointer(400, 250)
        time.sleep(3.4)
        self.assertTrue(all(value > 100 for value in self.bar_ink().values()))
        self.command('keypress', 'Ctrl+h')  # Always -> Hidden
        self.assertEqual(self.bar_ink(), {'top': 0, 'bottom': 0})
        self.command('keypress', 'Ctrl+h')  # Hidden -> Auto
        self.command('set_property', 'fullscreen', True)
        time.sleep(3.4)
        self.assertEqual(self.bar_ink(), {'top': 0, 'bottom': 0})
        self.assert_lua_healthy()

    def test_idle_screen_and_local_file_chooser(self):
        # Private chooser stand-ins exercise the real async subprocess path
        # without showing a native dialog on the user's desktop.
        chosen = self.path / '歌曲 ${literal} "quoted".mp4'
        shutil.copyfile(self.path / 'one.mp4', chosen)
        zenity = self.chooser_bin / 'zenity'
        zenity.write_text('#!/usr/bin/python3\nimport sys\nsys.exit(127)\n')
        zenity.chmod(0o700)
        kdialog = self.chooser_bin / 'kdialog'
        kdialog.write_text('#!/usr/bin/python3\nimport sys\nsys.stdout.write(' + repr(str(chosen) + '\n') + ')\n')
        kdialog.chmod(0o700)
        self.command('stop')
        self.wait('idle-active', bool)
        time.sleep(.2)
        self.command('keypress', 'Ctrl+o')
        self.wait('path', lambda value: value == str(chosen))
        self.wait('idle-active', lambda value: value is False)
        self.assert_lua_healthy()

    def test_queue_subtitles_mouse_keyboard_and_decoder_fallback(self):
        self.command('script-message', 'jwm-queue')
        time.sleep(.1)
        self.command('keypress', 'DOWN')
        self.command('keypress', 'ENTER')
        self.wait('playlist-pos', lambda value: value == 1)
        self.command('keypress', 'ESC')
        time.sleep(.1)
        self.click(682, 28)  # Queue button
        self.click(700, 128)  # First queue entry
        self.wait('playlist-pos', lambda value: value == 0)
        self.click(750, 28)  # Subtitle panel
        self.click(700, 128)  # Off row
        self.wait('sid', lambda value: value is False or value == 'no')
        self.click(700, 160)  # SRT row
        self.wait('sid', lambda value: value == 1)
        second_srt = self.path / 'another.srt'
        second_srt.write_text('1\n00:00:00,000 --> 00:00:29,000\nSecond synthetic subtitle\n')
        self.command('set_property', 'pause', True)
        self.command('seek', 6, 'absolute+exact')
        self.wait('time-pos', lambda value: value is not None and abs(value - 6) < .2)
        self.command('sub-add', str(second_srt), 'select')
        track = self.wait('sid', lambda value: isinstance(value, int) and value > 1)
        self.command('set_property', 'secondary-sid', 1)
        self.wait('current-tracks/sub2/id', lambda value: value == 1)
        self.wait('current-tracks/sub/id', lambda value: value == track)
        self.command('keypress', 'ESC')
        self.command('keypress', 's')
        self.command('keypress', 'ENTER')
        until = time.monotonic() + .35
        while time.monotonic() < until:
            self.assertEqual(self.command('get_property', 'sid'), track)
            time.sleep(.025)
        self.assertEqual(self.command('get_property', 'current-tracks/sub2/id'), 1)
        self.command('set_property', 'secondary-sid', 'no')
        self.wait('secondary-sid', lambda value: value is False or value == 'no')
        # Move up from the focused second track, not from the Off row.
        self.command('keypress', 'UP')
        self.command('keypress', 'ENTER')
        self.wait('sid', lambda value: value == 1)
        self.assertTrue(self.command('get_property', 'pause'))
        self.assertAlmostEqual(self.command('get_property', 'time-pos'), 6, delta=.2)
        self.assertEqual(self.command('get_property', 'playlist-pos'), 0)
        self.command('keypress', 'HOME')
        self.command('keypress', 'ENTER')
        self.wait('sid', lambda value: value is False or value == 'no')
        self.command('keypress', 'DOWN')
        self.command('keypress', 'ENTER')
        self.wait('sid', lambda value: value == 1)
        self.command('set_property', 'pause', False)
        self.click(828, 28)  # Settings panel
        self.click(700, 128)  # Software decode override
        self.wait('hwdec', lambda value: value in ('no', ['no']))
        self.click(700, 128)
        self.wait('hwdec', lambda value: value in ('auto-safe', ['auto-safe']))
        self.command('keypress', 'ESC')
        self.click(34, 568)  # Pause
        self.wait('pause', bool)
        self.click(487, 564)  # Middle of seek bar
        self.wait('time-pos', lambda value: value is not None and 14 < value < 16)
        self.drag(487, 564, 700, 450)  # Seek capture survives leaving the bar
        self.wait('time-pos', lambda value: value is not None and 25 < value < 28)
        self.click(487, 564)
        self.drag(135, 568, 190, 450)
        self.wait('volume', lambda value: value == 100)
        self.click(135, 568)  # Volume midpoint
        self.wait('volume', lambda value: value is not None and 48 < value < 52)
        self.click(76, 568)
        self.wait('mute', bool)
        self.click(886, 568)  # Speed panel
        self.click(700, 360)  # 1.25x
        self.wait('speed', lambda value: value == 1.25)
        self.command('keypress', 'ESC')
        self.click(34, 568)  # Resume
        self.wait('pause', lambda value: value is False)
        self.command('set_property', 'fullscreen', True)
        self.wait('fullscreen', bool)
        # The private X11 software sink must continue advancing after fallback.
        position = self.command('get_property', 'time-pos')
        time.sleep(.3)
        self.assertGreater(self.command('get_property', 'time-pos'), position)
        screenshot = os.environ.get('JWM_UI_SCREENSHOT')
        if screenshot:
            self.command('screenshot-to-file', screenshot, 'window')
        self.assert_seek_precision()
        self.command('quit')
        self.mpv.wait(3)
        self.log.seek(0)
        log = self.log.read() + (self.path / 'mpv-detail.log').read_text()
        self.assertNotIn('Lua error', log)
        self.assertNotIn('stack traceback', log)
        self.assertEqual(self.mpv.returncode, 0)

    def native_seek_key(self, key):
        # Deliver the chord through the X server, not mpv's IPC key injection.
        environment = {**os.environ, 'DISPLAY': self.display_name}
        windows = subprocess.check_output([
            'xdotool', 'search', '--onlyvisible', '--pid', str(self.mpv.pid)],
            env=environment, text=True, timeout=3).splitlines()
        self.assertEqual(len(windows), 1, f'expected one visible mpv window: {windows}')
        subprocess.run(['xdotool', 'windowfocus', '--sync', windows[0]],
                       env=environment, check=True, timeout=3)
        subprocess.run(['xdotool', 'key', '--clearmodifiers', 'ctrl+shift+' + key],
                       env=environment, check=True, timeout=3)

    def assert_seek_precision(self):
        # Distinct consecutive real frames, not just a mocked command or FPS guess.
        clip = self.path / 'frames.mkv'
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                        'testsrc2=size=320x180:rate=24:duration=6', '-c:v', 'mpeg4', '-g', '1',
                        str(clip)], check=True)
        self.command('set_property', 'fullscreen', False)
        self.command('set_property', 'pause', True)
        self.command('set_property', 'speed', 1)
        self.command('loadfile', str(clip), 'replace')
        self.wait('path', lambda value: value == str(clip))
        self.wait('duration', lambda value: value == 6)
        self.command('seek', 2, 'absolute+exact')
        self.wait('time-pos', lambda value: value is not None and abs(value - 2) < .01)
        self.click(738, 582)  # Full -> 100ms
        self.drag(487, 564, 499, 564)
        self.wait('time-pos', lambda value: value is not None and abs(value - 2.2) < .05)
        self.command('seek', 2, 'absolute+exact')
        self.wait('time-pos', lambda value: value is not None and abs(value - 2) < .01)
        self.native_seek_key('Down')  # 100ms -> Frame by actual X11 input

        def frame_bytes(name):
            filename = self.path / name
            filename.unlink(missing_ok=True)
            self.command('screenshot-to-file', str(filename), 'video')
            return filename.read_bytes()

        old = frame_bytes('before-step.png')
        self.native_seek_key('Right')
        self.wait('time-pos', lambda value: value is not None and abs(value - (2 + 1/24)) < .009)
        self.wait('pause', bool)
        following = frame_bytes('following-frame.png')
        self.assertNotEqual(following, old)
        self.drag(487, 564, 479, 564)
        self.wait('time-pos', lambda value: value is not None and abs(value - 2) < .009)
        self.assertEqual(frame_bytes('backward-drag.png'), old)
        self.drag(487, 564, 495, 564)
        self.wait('time-pos', lambda value: value is not None and abs(value - (2 + 1/24)) < .009)
        self.wait('pause', bool)
        self.assertEqual(frame_bytes('forward-drag.png'), following)

        # Its two last frames sit closer together than the nominal 24-fps period.
        # A nominal-FPS boundary guard drops the last frame on this fixture.
        tail = self.path / 'variable-rate-tail.mkv'
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                        'testsrc2=size=320x180:rate=24:duration=6', '-vf',
                        "settb=1/1000,setpts='if(eq(N,142),5970,if(eq(N,143),5990,N*1000/24))'",
                        '-fps_mode', 'passthrough', '-enc_time_base', '1:1000',
                        '-c:v', 'libx264', '-g', '1', str(tail)], check=True)
        self.command('loadfile', str(tail), 'replace')
        self.command('loadfile', str(clip), 'append')
        self.wait('path', lambda value: value == str(tail))
        self.wait('playlist-count', lambda value: value == 2)
        # mpv publishes path and playlist before initializing the new demuxer.
        # The previous clip was paused at 2.04 s; wait for a new displayed start.
        self.wait('time-pos', lambda value: value is not None and 0 <= value < .25)
        self.wait('seekable', bool)
        self.wait('seeking', lambda value: value is False)
        self.wait('pause', bool)
        self.command('set_property', 'keep-open', 'no')
        self.command('set_property', 'loop-file', 'inf')
        self.command('seek', 5.97, 'absolute+exact')
        self.wait('time-pos', lambda value: value is not None and abs(value - 5.97) < .006)
        self.wait('seeking', lambda value: value is False)
        self.wait('pause', bool)
        prior = frame_bytes('vfr-before.png')
        self.native_seek_key('Right')
        self.wait('time-pos', lambda value: value is not None and abs(value - 5.99) < .006)
        self.wait('pause', bool)
        last = frame_bytes('vfr-last.png')
        self.assertNotEqual(last, prior)
        self.wait('loop-file', lambda value: value in ('inf', True))
        self.wait('keep-open', lambda value: value in ('no', False))
        for loop_file in ('inf', 'no'):
            self.command('set_property', 'loop-file', loop_file)
            self.native_seek_key('Right')
            self.wait('pause', bool)
            self.wait('keep-open', lambda value: value in ('no', False))
            time.sleep(.15)  # allow an erroneous EOF repeat/queue transition
            self.assertEqual(self.command('get_property', 'path'), str(tail))
            self.assertEqual(self.command('get_property', 'playlist-pos'), 0)
            self.assertEqual(frame_bytes(f'vfr-no-advance-{loop_file}.png'), last)
        self.native_seek_key('Left')
        self.wait('time-pos', lambda value: value is not None and abs(value - 5.97) < .006)
        self.wait('seeking', lambda value: value is False)
        self.wait('pause', bool)
        # The seek PTS can be published before the new frame reaches the VO.
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            backward = frame_bytes('vfr-back-from-end.png')
            if backward == prior:
                break
            time.sleep(.04)
        else:
            self.fail(f'VFR back-step did not present the preceding frame: '
                      f'prior={len(prior)} last={len(last)} '
                      f'actual={len(backward)} is_last={backward == last}')
        # Normal, unpaused playback must still continue into the queued clip.
        self.command('set_property', 'pause', False)
        self.wait('path', lambda value: value == str(clip))
        self.command('set_property', 'pause', True)

        audio = self.path / 'precise-audio.wav'
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                        'sine=frequency=440:sample_rate=48000:duration=6', str(audio)], check=True)
        self.command('loadfile', str(audio), 'replace')
        self.wait('path', lambda value: value == str(audio))
        self.wait('track-list', lambda values: any(t['type'] == 'audio' for t in values or []))
        self.command('seek', 2, 'absolute+exact')
        self.wait('time-pos', lambda value: value is not None and abs(value - 2) < .006)
        self.native_seek_key('Right')
        self.wait('time-pos', lambda value: value is not None and abs(value - 2.01) < .006)
        self.native_seek_key('Left')
        self.wait('time-pos', lambda value: value is not None and abs(value - 2) < .006)
        self.assertTrue(self.command('get_property', 'pause'))
        self.assert_lua_healthy()

    def wait_queue_focus_pixel(self, selected_row):
        # Compare two footer-free row interiors, outside the labels, checkmarks,
        # rounded edges, and pointer. The selected row has the brighter fill.
        # The framebuffer is the acknowledgement that Lua consumed the key.
        deadline = time.monotonic() + 5
        scores = None
        while time.monotonic() < deadline:
            pixels = subprocess.check_output([
                'ffmpeg', '-v', 'error', '-f', 'x11grab', '-draw_mouse', '0',
                '-framerate', '30', '-video_size', '2x36',
                '-i', self.display_name + '+900,128', '-frames:v', '1',
                '-pix_fmt', 'rgb24', '-f', 'rawvideo', '-'], timeout=3)
            self.assertEqual(len(pixels), 2 * 36 * 3)
            scores = [sum(pixels[row * 32 * 6:(row * 32 + 2) * 6]) / 4 for row in (0, 1)]
            if scores[selected_row] - scores[1 - selected_row] > 14:
                return
            time.sleep(.05)
        self.fail(f'Queue focus row {selected_row + 1} did not render: {scores}')

    def test_queue_keyboard_focus_and_endpoints_do_not_start_playback(self):
        # Use repeated filenames: opening and choosing work by the exact
        # playlist position, not by whether the displayed filename matches.
        for _ in range(8):
            self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        self.wait('playlist-count', lambda value: value == 10)
        self.command('set_property', 'pause', True)
        self.command('set_property', 'playlist-pos', 8)
        self.wait('playlist-playing-pos', lambda value: value == 8)
        entry = self.command('get_property', 'playlist')[8]['id']
        self.command('set_property', 'playlist-current-pos', 0)
        self.wait('playlist', lambda value: value and value[0].get('current') and value[8].get('playing'))
        self.command('script-message', 'jwm-queue')
        time.sleep(.15)
        self.assertEqual(self.command('get_property', 'playlist-pos'), 0)
        self.assertEqual(self.command('get_property', 'playlist-playing-pos'), 8)
        self.assertTrue(self.command('get_property', 'pause'))
        self.command('keypress', 'ENTER')
        self.wait('playlist-pos', lambda value: value == 8)
        self.wait('pause', lambda value: value is False)
        self.assertEqual(self.command('get_property', 'playlist')[8]['id'], entry)
        self.command('set_property', 'pause', True)
        self.command('keypress', 'END')
        time.sleep(.12)
        self.assertEqual(self.command('get_property', 'playlist-pos'), 8)
        self.assertTrue(self.command('get_property', 'pause'))
        self.command('keypress', 'ENTER')
        self.wait('playlist-pos', lambda value: value == 9)
        self.command('keypress', 'HOME')
        time.sleep(.12)
        self.assertEqual(self.command('get_property', 'playlist-pos'), 9)
        self.command('keypress', 'ENTER')
        self.wait('playlist-playing-pos', lambda value: value == 0)

        # Navigate one row, then move the focused duplicate while the Queue
        # remains open. The underlying decoder must stay on the old entry.
        self.command('set_property', 'pause', True)
        queue = self.command('get_property', 'playlist')
        original = queue[0]['id']
        focused = queue[1]['id']
        self.assertEqual(queue[0]['filename'], queue[1]['filename'])
        self.assertNotEqual(original, focused)
        self.move_pointer(400, 250)
        self.wait_queue_focus_pixel(0)
        self.command('keypress', 'DOWN')
        self.wait_queue_focus_pixel(1)
        self.command('playlist-move', 1, 9)
        live = self.wait('playlist', lambda rows: rows and rows[1]['id'] != focused)
        focused_pos = next(i for i, row in enumerate(live) if row['id'] == focused)
        self.assertGreater(focused_pos, 1)
        self.assertEqual(live[self.command('get_property', 'playlist-playing-pos')]['id'], original)
        self.assertTrue(self.command('get_property', 'pause'))
        self.command('keypress', 'ENTER')
        self.wait('playlist-playing-pos', lambda value: value == focused_pos)
        self.assertEqual(self.command('get_property', 'playlist')[focused_pos]['id'], focused)
        self.command('keypress', 'ESC')
        self.assertEqual(self.command('get_property', 'playlist-count'), 10)
        self.assert_lua_healthy()

    def test_choose_audio_tracks_without_replacing_playback(self):
        path = self.path / 'dual.mkv'
        subprocess.run(['ffmpeg', '-v', 'error', '-i', str(self.path / 'one.mp4'),
                        '-f', 'lavfi', '-i', 'sine=frequency=440:duration=30',
                        '-f', 'lavfi', '-i', 'sine=frequency=880:duration=30',
                        '-map', '0:v:0', '-map', '1:a:0', '-map', '2:a:0',
                        '-c:v', 'copy', '-c:a', 'aac',
                        '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=jpn',
                        '-metadata:s:a:0', 'title=Dub', '-metadata:s:a:1', 'title=Dub',
                        str(path)], check=True)
        self.command('set_property', 'pause', True)
        self.command('loadfile', str(path), 'replace')
        tracks = self.wait('track-list',
                           lambda v: [t.get('lang') for t in v or [] if t['type'] == 'audio']
                           == ['eng', 'jpn'])
        first, second = [t['id'] for t in tracks if t['type'] == 'audio']
        self.wait('aid', lambda value: value == first)
        self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        queue = self.wait('playlist', lambda value: len(value or []) == 2)
        queue_ids = [entry['id'] for entry in queue]
        position = self.command('get_property', 'playlist-pos')
        self.command('seek', 11, 'absolute+exact')
        self.wait('time-pos', lambda v: v is not None and abs(v - 11) < .2)
        self.click(828, 28)  # Settings
        self.click(700, 160)  # Audio tracks
        self.command('keypress', 'DOWN')
        self.command('keypress', 'ENTER')
        self.wait('aid', lambda value: value == second)
        self.command('keypress', 'ESC')
        self.command('keypress', 'Ctrl+Alt+a')
        self.command('keypress', 'ENTER')
        until = time.monotonic() + .35
        while time.monotonic() < until:
            self.assertEqual(self.command('get_property', 'aid'), second)
            time.sleep(.025)
        # A later deliberate change proves the keyboard is in the reopened panel.
        self.command('keypress', 'UP')
        self.command('keypress', 'ENTER')
        self.wait('aid', lambda value: value == first)
        self.assertEqual(self.command('get_property', 'playlist-pos'), position)
        self.assertEqual([entry['id'] for entry in self.command('get_property', 'playlist')],
                         queue_ids)
        self.assertTrue(self.command('get_property', 'pause'))
        self.assertAlmostEqual(self.command('get_property', 'time-pos'), 11, delta=.2)
        self.assert_lua_healthy()

    def test_repeat_queue_order_shuffle_and_actual_reverse_playback(self):
        self.command('set_property', 'pause', True)
        self.command('seek', 8, 'absolute+exact')
        self.wait('time-pos', lambda v: v is not None and 7.8 < v < 8.2)
        self.command('loadfile', str(self.path / 'one.mp4'), 'append')
        original = self.command('get_property', 'playlist')
        ids = [entry['id'] for entry in original]
        current = next(entry['id'] for entry in original if entry.get('current'))
        self.click(210, 28)
        time.sleep(.1)
        self.command('keypress', 'r')
        self.wait('loop-file', lambda v: v == 'inf')
        self.command('keypress', 'r')
        self.wait('loop-playlist', lambda v: v == 'inf')
        self.command('keypress', 'r')
        self.wait('loop-file', lambda v: v in ('no', False))
        self.wait('loop-playlist', lambda v: v in ('no', False))
        self.command('keypress', 'Ctrl+r')
        self.wait('playlist', lambda v: [entry['id'] for entry in v or []] == ids[::-1])
        reordered = self.command('get_property', 'playlist')
        self.assertEqual(next(entry['id'] for entry in reordered if entry.get('current')), current)
        self.assertTrue(self.command('get_property', 'pause'))
        self.assertAlmostEqual(self.command('get_property', 'time-pos'), 8, delta=.2)
        self.command('keypress', 'Ctrl+r')
        self.wait('playlist', lambda v: [entry['id'] for entry in v or []] == ids)
        self.command('keypress', 'Ctrl+Shift+s')
        self.wait('shuffle', bool)
        self.assertEqual(sorted(entry['id'] for entry in self.command('get_property', 'playlist')), sorted(ids))
        self.command('keypress', 'Ctrl+Shift+s')
        self.wait('shuffle', lambda v: v is False)
        self.wait('playlist', lambda v: [entry['id'] for entry in v or []] == ids)
        self.command('keypress', 'Ctrl+Shift+r')
        self.wait('play-direction', lambda v: v == 'backward')
        screenshot = os.environ.get('JWM_PLAYBACK_SCREENSHOT')
        if screenshot:
            time.sleep(.25)  # Let the property observer redraw the paused OSD.
            self.command('screenshot-to-file', screenshot, 'window')
        self.command('set_property', 'pause', False)
        self.wait('time-pos', lambda v: v is not None and v < 7.5)
        self.command('keypress', 'Ctrl+Shift+r')
        self.wait('play-direction', lambda v: v == 'forward')
        position = self.command('get_property', 'time-pos')
        self.wait('time-pos', lambda v: v is not None and v > position + .3)
        # The same direction control must reverse audio, not only video frames.
        audio = self.path / 'reverse-audio.wav'
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                        'sine=frequency=440:duration=12', str(audio)], check=True)
        self.command('loadfile', str(audio), 'replace')
        self.wait('path', lambda v: v == str(audio))
        self.wait('duration', lambda v: v is not None and 11.8 < v < 12.2)
        self.wait('seekable', bool)
        self.command('set_property', 'pause', True)
        self.command('seek', 8, 'absolute+exact')
        self.wait('time-pos', lambda v: v is not None and 7.8 < v < 8.2)
        self.command('keypress', 'Ctrl+Shift+r')
        self.wait('play-direction', lambda v: v == 'backward')
        self.command('set_property', 'pause', False)
        self.wait('time-pos', lambda v: v is not None and v < 7.5)
        self.command('set_property', 'pause', True)
        self.command('keypress', 'Ctrl+Shift+r')
        self.wait('play-direction', lambda v: v == 'forward')
        self.command('seek', 0, 'absolute+exact')
        self.wait('time-pos', lambda v: v is not None and v < .1)
        self.command('keypress', 'Ctrl+Shift+r')
        self.wait('play-direction', lambda v: v == 'backward')
        self.wait('time-pos', lambda v: v is not None and v > 11)
        self.assertTrue(self.command('get_property', 'pause'))
        self.assert_lua_healthy()


if __name__ == '__main__':
    unittest.main()
