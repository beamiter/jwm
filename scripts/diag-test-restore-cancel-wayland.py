#!/usr/bin/env python3
"""Diagnostic native Wayland exit fixture, on an owned Xvfb or DRI3 nested output.

A failing invariant always produces status=failure and exits nonzero, including
--diagnose. X is only the output host/input injector, never the client protocol.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import traceback
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('exit_x11', ROOT / 'scripts/test-terminal-exit-x11.py')
X11 = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(X11)


def events(path):
    if not path.exists():
        return []
    return [line.split() for line in path.read_text().splitlines() if len(line.split()) >= 3]


def key_received(rows, key):
    return any(row[2] == 'key' and len(row) >= 7 and row[5] == str(key)
               and 'Pressed' in row[6] for row in rows)


def native_row(rows, pid):
    return X11.producer_row(rows, {'pid': pid})


def cursor_region_matches(image, x, y, hotspot):
    """Only the requested 24x18 magenta surface may cover the blue client."""
    for row in range(y - 32, y + 32):
        for col in range(x - 32, x + 32):
            r, g, b = image.getpixel((col, row))
            mark = (hotspot is not None
                    and 0 <= col - x + hotspot[0] < 24
                    and 0 <= row - y + hotspot[1] < 18)
            if mark:
                if r < 210 or g > 40 or b < 210:
                    return False
            elif r > 70 or g > 70 or b < 180:
                return False
    return True


def verify_cursor(capture, log, outer, output, run, wait):
    # offset(3,-2) subtracts from (7,5) exactly once. The last two
    # set_cursor calls reuse the attachment and only change its hotspot.
    cases = [('custom', 240, 0, (7, 5)), ('hidden', 640, 1, None),
             ('offset', 880, 2, (4, 7)), ('hotspot', 1080, 3, (13, 9)),
             ('restored', 240, 0, (7, 5))]
    results = []
    previous = None
    y = 320
    for label, x, phase, hotspot in cases:
        start = len(events(log))
        run('xdotool', 'mousemove', '--window', outer, x, y)
        wait(lambda: any(row[2:4] == ['cursor_request', str(phase)]
                         for row in events(log)[start:]), 'cursor request ' + label, timeout=4)
        if hotspot:
            wait(lambda: any(row[2] == 'cursor_frame' for row in events(log)[start:]),
                 'cursor frame callback ' + label, timeout=4)
        def shown():
            image = capture.grab()
            return (cursor_region_matches(image, x, y, hotspot)
                    and (previous is None or cursor_region_matches(image, previous, y, None))
                    and image)
        try:
            frame = wait(shown, 'cursor pixels ' + label, timeout=4)
        except AssertionError:
            capture.grab().save(output / ('cursor-failure-' + label + '.png'))
            raise
        frame.crop((x-32, y-32, x+32, y+32)).save(output / ('cursor-' + label + '.png'))
        results.append({'phase': label, 'position': [x, y], 'hotspot': hotspot,
                        'events': events(log)[start:]})
        previous = x
    return results


def first_capture_then_focus(grab, read_focus, clock=time.monotonic):
    """Keep IPC off the first capture path; timestamps bound the whole grab."""
    begin = clock()
    image = grab()
    end = clock()
    focus_row = read_focus()
    focus_observed = clock()
    return (begin, image, end), focus_row, focus_observed


def xpresent_probe(display_name, outer, move):
    """Count real host Present events and require an input-driven control."""
    import ctypes as C
    present = C.CDLL('libXpresent.so.1')
    probe = X11.RootCapture(display_name)
    lib, display = probe.lib, probe.display
    integer = C.c_int
    p, xid = C.c_void_p, C.c_ulong
    lib.XSync.argtypes = [p, integer]
    lib.XPending.argtypes = [p]
    lib.XNextEvent.argtypes = [p,p]
    present.XPresentSelectInput.argtypes = [p, xid, C.c_uint]
    present.XPresentSelectInput.restype = xid
    present.XPresentQueryExtension.argtypes = [p] + [C.POINTER(integer)] * 3

    class GenericEvent(C.Structure):
        _fields_ = [('type',integer),('serial',xid),('sent',integer),('display',p),
                    ('extension',integer),('evtype',integer)]

    def drain():
        lib.XSync(display, 0)
        data = (C.c_long*24)()  # XEvent
        count = 0
        for _ in range(lib.XPending(display)):
            lib.XNextEvent(display, C.byref(data))
            ev = GenericEvent.from_buffer(data)
            if ev.type == 35 and ev.extension == opcode.value and ev.evtype == 1:
                count += 1
        return count
    try:
        opcode, base, error = integer(), integer(), integer()
        if not present.XPresentQueryExtension(display, C.byref(opcode), C.byref(base), C.byref(error)):
            raise RuntimeError('missing X Present extension')
        if not present.XPresentSelectInput(display, outer, 2):  # PresentCompleteNotifyMask
            raise RuntimeError('could not subscribe to X Present')
        lib.XSync(display, 0)
        time.sleep(2)
        drain()
        time.sleep(2)
        idle = drain()
        for x in (100,400,700,1100):
            move(x,300)
            time.sleep(.12)
        time.sleep(.2)
        motion = drain()
        time.sleep(2)
        quiet = drain()
        return dict(idle=idle, motion=motion, quiet=quiet, idle_seconds=2)
    finally:
        probe.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--backend', choices=['wayland-winit', 'wayland-x11'], default='wayland-winit')
    parser.add_argument('--dri3-render-node', type=Path,
                        help='Use a private headless Sway/Xwayland with this DRM render node')
    parser.add_argument('--bin-dir', type=Path, default=ROOT / 'target/release')
    parser.add_argument('--client-bin', type=Path, default=ROOT / 'crates/jwm_shell/target/debug/examples/native_shell_client')
    parser.add_argument('--evidence-dir', type=Path, default=ROOT / 'artifacts/terminal-exit-wayland')
    parser.add_argument('--diagnose', action='store_true', help='Collect later cases after a failed invariant; never converts failure to success')
    parser.add_argument('--check-cursor', action='store_true',
                        help='Also verify native custom/hidden pointer pixels and callbacks')
    parser.add_argument('--self-test', action='store_true')
    args = parser.parse_args()
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(Offline)
        return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1
    output = args.evidence_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    report = {'status': 'running', 'backend': args.backend, 'transport': 'native wl_shm/xdg-shell',
              'cases': [], 'failures': [], 'limits': ['Above unsupported: no native xdg-shell above request/IPC',
                'No OR, password lock, DRM/KMS or physical GPU validation',
                'Pointer during-hide probe covers ordinary floating overlap; other cases check after-hide receipt',
                'Host XGetImage captures presented native composition, not XWayland clients']}
    children, pending, capture = [], {}, None
    host = X11.FIXTURE.Children()
    term_pid = None
    with tempfile.TemporaryDirectory(prefix='jwm-native-exit-') as directory:
        work = Path(directory)
        env = X11.FIXTURE.isolated_environment()
        for key, leaf in [('HOME', 'home'), ('XDG_RUNTIME_DIR', 'runtime'), ('XDG_CONFIG_HOME', 'config'),
                          ('XDG_CACHE_HOME', 'cache'), ('XDG_DATA_HOME', 'data'), ('XDG_STATE_HOME', 'state')]:
            (work / leaf).mkdir(mode=0o700)
            env[key] = str(work / leaf)
        env.update(LIBGL_ALWAYS_SOFTWARE='1', WINIT_X11_SCALE_FACTOR='1',
                   DBUS_SYSTEM_BUS_ADDRESS='unix:path=' + str(work / 'absent-system-bus'))
        log = (output / 'session.log').open('w')
        def run(*argv):
            return subprocess.check_output(list(map(str, argv)), env=env, stderr=log, text=True, timeout=15)
        def spawn(argv, child_env=None, **kwargs):
            process = subprocess.Popen(list(map(str, argv)), env=child_env or env, stdout=log, stderr=log,
                                       start_new_session=True, **kwargs)
            children.append(process)
            return process
        def wait(predicate, label, timeout=15):
            deadline, last = time.monotonic() + timeout, None
            while time.monotonic() < deadline:
                try:
                    value = predicate()
                    if value:
                        return value
                except (OSError, ValueError, subprocess.SubprocessError) as error:
                    last = str(error)
                time.sleep(.02)
            raise AssertionError(f'{label}: timeout; last={last}')
        def msg(name, values=None):
            argv = [args.bin_dir.resolve() / 'jwm-tool', 'msg', name, '--raw']
            if values is not None:
                argv += ['--args', json.dumps(values)]
            response = json.loads(run(*argv))
            assert response.get('success', True), response
            return response.get('data', response)
        def check(condition, message):
            if not condition:
                report['failures'].append(message)
        def hotkey():
            start = time.monotonic()
            run('xdotool', 'key', '--clearmodifiers', 'alt+shift+n')
            return start, time.monotonic()
        try:
            servers = ('sway', 'Xwayland', 'xdpyinfo') if args.dri3_render_node else ('Xvfb',)
            for tool in (*servers, 'xdotool', 'dbus-run-session'):
                assert shutil.which(tool), f'missing {tool}'
            for executable in (args.bin_dir / 'jwm', args.bin_dir / 'jwm-tool', args.client_bin):
                assert executable.is_file() and os.access(executable, os.X_OK), f'missing executable {executable}'
            if args.dri3_render_node:
                env['DISPLAY'] = host.xwayland(env, output, args.dri3_render_node)
                report['host'] = {'server': 'Xwayland', 'dri3': True,
                                  'render_node': str(args.dri3_render_node.resolve())}
            else:
                report['host'] = {'server': 'Xvfb'}
                read, write = os.pipe()
                try:
                    spawn(['Xvfb', '-displayfd', write, '-screen', '0', '1280x800x24', '-nolisten', 'tcp', '-noreset'], pass_fds=(write,))
                    os.close(write)
                    write = None
                    env['DISPLAY'] = ':' + X11.FIXTURE.read_display_number(read, 10)
                finally:
                    os.close(read)
                    if write is not None:
                        os.close(write)
            binary = args.bin_dir.resolve() / 'jwm'
            run(binary, '--backend', args.backend, '--gen-config')
            config = work / 'config/jwm/config_wayland.toml'
            text = config.read_text()
            for section, key, value, required in [('status_bar', 'show_bar', 'false', True),
                    ('status_bar', 'name', '"/bin/true"', True),
                    ('animation', 'enabled', 'true', True), ('animation', 'duration_ms', '1000', True),
                    ('animation', 'speed', '"normal"', True), ('animation', 'easing', '"ease-out"', True)]:
                text = X11.FIXTURE.edit_setting(text, section, key, value, required)
            text = X11.FIXTURE.disable_desktop_shell(text)
            config.write_text(text)
            (output / 'config_wayland.toml').write_text(text)
            run(binary, '--backend', args.backend, '--check-config')
            spawn(['dbus-run-session', '--', binary, '--backend', args.backend])
            outer = int(wait(lambda: run('xdotool', 'search', '--name', 'JWM ').splitlines()[0], 'outer output'))
            run('xdotool', 'windowsize', outer, 1280, 800)
            run('xdotool', 'windowfocus', outer)
            wait(lambda: any(row['w'] == 1280 and row['h'] == 800 for row in msg('get_monitors')), 'physical nested output')
            shell = msg('get_desktop_shell')
            assert shell['host'].get('pid') is None, 'unexpected Shell in private compositor'
            wayland = wait(lambda: next((p.name for p in (work / 'runtime').glob('wayland-*') if p.is_socket()), None), 'owned native socket')
            capture = X11.RootCapture(env['DISPLAY'])
            capture.root = outer  # Capture output drawable, independent of host position/borders.
            report['outer_xid'] = outer
            report['wayland_socket'] = wayland
            report['client_environment'] = {'DISPLAY': None, 'WAYLAND_DISPLAY': wayland, 'XDG_RUNTIME_DIR': str(work / 'runtime')}
            report['limits'] = ['IPC opens the shared chooser; native keyboard travels through the owned X11 host',
                                'Not a physical gesture, DRM/KMS or physical monitor test']
            native_env = dict(env, WAYLAND_DISPLAY=wayland)
            native_env.pop('DISPLAY', None)
            owners = {}
            for title, color in (('AuxAlphaWayland','aa2020'), ('BetaWindowProof','20aa20'),
                                 ('VisibleNeighbor','2020aa')):
                client = spawn([args.client_bin.resolve(), '--title', title, '--color', color], native_env)
                row = wait(lambda: native_row(msg('get_windows'), client.pid), 'native PID: ' + title)
                assert row['name'] == title, row
                owners[title] = row['id']
            alpha, beta, neighbor = (owners[k] for k in ('AuxAlphaWayland','BetaWindowProof','VisibleNeighbor'))

            def focused(window):
                return any(w['id'] == window and w['is_focused'] for w in msg('get_windows'))

            def states():
                return {w['id']: w['is_minimized'] for w in msg('get_windows') if w['id'] in owners.values()}

            for wid in (alpha, beta):
                msg('focus_window', {'id': wid})
                wait(lambda: focused(wid), 'focus before minimizing')
                msg('minimize', {})
                wait(lambda: states().get(wid) is True, 'minimize exact owner')
            msg('focus_window', {'id': neighbor})
            wait(lambda: focused(neighbor), 'visible neighbor acquires focus')
            run('xdotool', 'mousemove', '--window', outer, 700, 540)
            baseline = {alpha: True, beta: True, neighbor: False}
            assert states() == baseline
            active_tags = msg('get_monitors')[0]['active_tags']

            def open_restore():
                from PIL import ImageChops
                box = (180, 60, 1100, 610)
                before = capture.grab().convert('RGB').crop(box)
                ipc_path = work / 'runtime/jwm-ipc.sock'
                reply = X11.FIXTURE.command(ipc_path, 'restore_preview', {}, expect=False)
                assert reply.get('success'), f'restore_preview direct IPC reply: {reply}'
                wait(lambda: msg('get_system_ui')['active'], 'shared restore chooser')
                def visible_frame():
                    img = capture.grab().convert('RGB')
                    difference = ImageChops.difference(img.crop(box), before)
                    bounds = difference.getbbox()
                    # Ignore small cursor/decoration-only changes in the owned host.
                    if bounds and bounds[2]-bounds[0] >= 130 and bounds[3]-bounds[1] >= 50:
                        return img
                    return None
                img = wait(visible_frame, 'visible restore chooser frame')
                assert states() == baseline
                return img

            def key(*names):
                run('xdotool', 'key', '--clearmodifiers', *names)

            pending['two-minimized-restore-chooser'] = open_restore()
            key('Escape')
            wait(lambda: not msg('get_system_ui')['active'], 'Escape dismisses chooser')
            assert states() == baseline and focused(neighbor), 'cancel changed minimized states or focus'
            assert msg('get_monitors')[0]['active_tags'] == active_tags

            open_restore()
            key(*list('betawindowproof'))
            key('Return')
            wait(lambda: not msg('get_system_ui')['active'] and focused(beta), 'confirm restores exact Beta')
            assert states() == {alpha: True, beta: False, neighbor: False}
            assert msg('get_monitors')[0]['active_tags'] == active_tags
            pending['after-selective-restore'] = capture.grab()
            report['restore'] = {'cancel_preserved': True, 'confirmed': 'BetaWindowProof',
                                 'unselected_still_minimized': True, 'workspace_unchanged': True,
                                 'open_transport': 'IPC restore_preview', 'keys': 'XTEST via native Wayland',
                                 'physical_gesture': False}
        except Exception as error:
            report['failures'].append(str(error))
            report['traceback'] = traceback.format_exc()
        finally:
            # Scratchpad was spawned by the compositor, not subprocess.Popen.
            # Terminate only the PID authenticated by our private event log.
            if term_pid is not None:
                try:
                    os.kill(term_pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
            if capture:
                report['capture_format'] = capture.metadata
                capture.close()
            for name, image in pending.items():
                image.save(output / (name+'.png'))
            for child in reversed(children):
                if child.poll() is None:
                    os.killpg(child.pid, signal.SIGTERM)
                    try:
                        child.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        os.killpg(child.pid, signal.SIGKILL)
                        child.wait(timeout=4)
            host.close()
            log.close()
            report['status'] = 'failure' if report['failures'] else 'success'
            (output / 'report.json').write_text(json.dumps(report, indent=2)+'\n')
            print(json.dumps(report, indent=2))
    return 1 if report['failures'] else 0


class Offline(unittest.TestCase):
    def test_exact_cursor_region_and_hidden_background(self):
        from PIL import Image
        image = Image.new("RGB", (64, 64), "#2020ef")
        self.assertTrue(cursor_region_matches(image, 32, 32, None))
        self.assertFalse(cursor_region_matches(image, 32, 32, (7, 5)))
        image.paste("#ff00ff", (25, 27, 49, 45))
        self.assertTrue(cursor_region_matches(image, 32, 32, (7, 5)))
        self.assertFalse(cursor_region_matches(image, 32, 32, (6, 5)))
        self.assertFalse(cursor_region_matches(image, 32, 32, None))
        image.putpixel((50, 42), (255, 0, 255))
        self.assertFalse(cursor_region_matches(image, 32, 32, (7, 5)))

    def test_pid_not_window_id(self):
        self.assertEqual(native_row([{'id': 4, 'pid': 201}], 201)['id'], 4)
        self.assertIsNone(native_row([{'id': 201, 'pid': 99}], 201))
    def test_keyboard_ack(self):
        rows = [['201', '100', 'key', '8', '22', '48', 'Value(Pressed)']]
        self.assertTrue(key_received(rows, 48))
        self.assertFalse(key_received(rows, 46))
        self.assertFalse(key_received([['201', '100', 'keyboard_enter', '8']], 48))
    def test_coverage_is_strict(self):
        with self.assertRaises(AssertionError):
            X11.assert_full_coverage([{'checked': True, 'seconds': .2}], .8, 'offline')
    def test_first_capture_precedes_focus_without_extra_grab(self):
        calls = []
        ticks = iter([10.049, 10.085, 10.097])
        image, focus = object(), {'is_focused': False}
        def grab():
            calls.append('grab')
            return image
        def read_focus():
            calls.append('focus')
            return focus
        first, observed_focus, observed_at = first_capture_then_focus(
            grab, read_focus, lambda: next(ticks))
        self.assertEqual(calls, ['grab', 'focus'])
        self.assertEqual(first, (10.049, image, 10.085))
        self.assertIs(observed_focus, focus)
        self.assertEqual(observed_at, 10.097)
        # A grab beginning early but finishing late is NOT early evidence.
        with self.assertRaisesRegex(AssertionError, 'missing early'):
            X11.assert_full_coverage([
                {'checked': True, 'seconds': .085},
                {'checked': True, 'seconds': .15},
                {'checked': True, 'seconds': .23},
                {'checked': False, 'seconds': 1.15}], .248, 'offline')
    def test_slow_first_capture_counts_against_focus_deadline(self):
        ticks = iter([20.04, 20.201, 20.21])
        _, _, observed_at = first_capture_then_focus(
            lambda: object(), lambda: {'is_focused': False}, lambda: next(ticks))
        # The caller still measures from key start, not from capture completion.
        self.assertGreater(observed_at - 20., .2)
    def test_event_log(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/'events'
            self.assertEqual(events(path), [])
            path.write_text('201 100 start\n201 101 keyboard_leave 5\n')
            self.assertEqual(events(path)[1][2], 'keyboard_leave')


if __name__ == '__main__':
    raise SystemExit(main())
