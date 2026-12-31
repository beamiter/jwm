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


def fullscreen_cursor_matches(image, x, y, hotspot):
    """The old client buffer may still cover the cursor but miss the new edges."""
    width, height = image.size
    if not (32 <= x <= width - 32 and 32 <= y <= height - 32):
        return False
    if not cursor_region_matches(image, x, y, hotspot):
        return False
    # Check every pixel outside the already verified cursor region. A single
    # blue sample in each corner would miss stale cursor or damage rectangles.
    for left, top, right, bottom in ((0, 0, width, y - 32),
                                     (0, y + 32, width, height),
                                     (0, y - 32, x - 32, y + 32),
                                     (x + 32, y - 32, width, y + 32)):
        if right > left and bottom > top:
            red, green, blue = image.crop((left, top, right, bottom)).getextrema()
            if red[1] > 70 or green[1] > 70 or blue[0] < 180:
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


def verify_cursor_resize(capture, log, outer, wait):
    """Queue motion and resize together on the owned X connection, in both orders."""
    import ctypes as C
    lib, display = capture.lib, capture.display
    lib.XWarpPointer.argtypes = [C.c_void_p, C.c_ulong, C.c_ulong, C.c_int, C.c_int,
                                 C.c_uint, C.c_uint, C.c_int, C.c_int]
    lib.XResizeWindow.argtypes = [C.c_void_p, C.c_ulong, C.c_uint, C.c_uint]
    lib.XSync.argtypes = [C.c_void_p, C.c_int]
    # Both points are inside both extents. The client uses a magenta cursor
    # below x=400 and hides it from x=400 to 799. A second transformation of
    # the original window pixels crosses that boundary in either direction.
    samples = []
    for motion_first in (True, False):
        for width, height, x, y, hotspot in [(811, 501, 325, 260, (7, 5)),
                                              (1280, 800, 510, 265, None)]:
            start = len(events(log))
            if motion_first:
                lib.XWarpPointer(display, 0, outer, 0, 0, 0, 0, x, y)
            lib.XResizeWindow(display, outer, width, height)
            if not motion_first:
                lib.XWarpPointer(display, 0, outer, 0, 0, 0, 0, x, y)
            lib.XSync(display, False)

            def received():
                rows = events(log)[start:]
                if any(row[2:5] == ['commit', str(width), str(height)] for row in rows):
                    motion = [row for row in rows if row[2] == 'motion']
                    return motion and motion[-1]

            row = wait(received, f'native motion and {width}x{height} buffer', timeout=4)
            actual = tuple(map(float, row[3:5]))
            assert actual == (x, y), f'motion_first={motion_first}: {(x, y)} became {actual}'
            captures = 0

            def presented():
                nonlocal captures
                image = capture.grab()
                captures += 1
                return image.size == (width, height) and fullscreen_cursor_matches(image, x, y, hotspot)

            wait(presented, 'resized fullscreen buffer and cursor pixels', timeout=4)
            samples.append(dict(motion_first=motion_first, size=[width, height],
                                position=actual, post_commit_captures=captures))
    return samples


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
                   JWM_NESTED_XWAYLAND='0',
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
            if args.dri3_render_node and args.backend == 'wayland-x11':
                counts = xpresent_probe(env['DISPLAY'], outer,
                    lambda x, y: run('xdotool', 'mousemove', '--window', outer, x, y))
                report['present_probe'] = counts
                check(counts['motion'] > 0, 'X Present control motion produced no completion')
                check(counts['idle'] == counts['quiet'] == 0, 'idle redraw after X Present completion')
            if args.check_cursor:
                run('xdotool', 'mousemove', '--window', outer, 640, 400)
                cursor_log = output / 'cursor.events'
                cursor_log.write_text('')
                client_env = dict(env, WAYLAND_DISPLAY=wayland, JWM_TEST_EVENT_LOG=str(cursor_log))
                client_env.pop('DISPLAY', None)
                client = spawn([args.client_bin.resolve(), '--fullscreen', '--cursor-probe',
                                '--title', 'NativeCursorProbe', '--color', '2020ef'], client_env)
                wait(lambda: (native_row(msg('get_windows'), client.pid) or {}).get('is_fullscreen'),
                     'fullscreen native cursor client')
                wait(lambda: any(row[2:5] == ['commit', '1280', '800'] for row in events(cursor_log)),
                     'fullscreen native cursor buffer')
                # The host pointer can already be at center before the
                # client maps. Establish focus through a real motion event.
                run('xdotool', 'mousemove', '--window', outer, 600, 320)
                wait(lambda: any(row[2:4] == ['cursor_request', '1'] for row in events(cursor_log)),
                     'initial hidden cursor')
                time.sleep(1.2)
                report['cursor'] = verify_cursor(capture, cursor_log, outer, output, run, wait)
                report['cursor_resize'] = verify_cursor_resize(capture, cursor_log, outer, wait)
                os.killpg(client.pid, signal.SIGTERM)
                client.wait(timeout=5)
                wait(lambda: not native_row(msg('get_windows'), client.pid), 'cursor client retired')
                run('xdotool', 'mousemove', '--window', outer, 640, 400)
                time.sleep(1.2)
            term_log = output / 'term.events'
            term_log.write_text('')
            # env exec preserves PID; DISPLAY is absent in the real native client.
            command = ['/usr/bin/env', '-u', 'DISPLAY', 'WAYLAND_DISPLAY=' + wayland,
                       'JWM_TEST_EVENT_LOG=' + str(term_log), str(args.client_bin.resolve()),
                       '--title', 'NativeExitTerm', '--color', 'ef2020']
            msg('togglescratchpad', {'cmd': ['term'] + command})
            term_pid = int(wait(lambda: events(term_log), 'native terminal start')[0][0])
            term = wait(lambda: native_row(msg('get_windows'), term_pid), 'native terminal PID mapping')
            report['term'] = term
            assert term['is_scratchpad'] and msg('get_scratchpads').get('term') == term['id'], 'native scratchpad identity'
            time.sleep(1.2)
            for kind in ('floating', 'pip', 'fullscreen'):
                case = {'case': kind, 'frames': []}
                report['cases'].append(case)
                bg_log = output / (kind + '.events')
                bg_log.write_text('')
                native_env = dict(env, WAYLAND_DISPLAY=wayland, JWM_TEST_EVENT_LOG=str(bg_log))
                native_env.pop('DISPLAY', None)
                argv = [args.client_bin.resolve(), '--title', 'NativeExitBackground', '--color', '2020ef']
                if kind == 'fullscreen':
                    argv.append('--fullscreen')
                background = spawn(argv, native_env)
                try:
                    bg = wait(lambda: native_row(msg('get_windows'), background.pid), 'native background PID mapping')
                    msg('focus_window', {'id': bg['id']})
                    if kind == 'pip':
                        msg('togglepip')
                    elif kind == 'floating' and not bg['is_floating']:
                        msg('togglefloating')
                    time.sleep(1.2)
                    if native_row(msg('get_windows'), term_pid)['tags'] != 0:
                        hotkey(); time.sleep(1.2)
                    hotkey(); time.sleep(1.2)
                    term = native_row(msg('get_windows'), term_pid)
                    bg = native_row(msg('get_windows'), background.pid)
                    case.update(terminal=term, background=bg)
                    expected_flag = {'floating': 'is_floating', 'pip': 'is_pip', 'fullscreen': 'is_fullscreen'}[kind]
                    assert bg.get(expected_flag), f'{kind}: background state {expected_flag} not established'
                    assert term['is_focused'], 'terminal reveal focus'
                    # Real protocol ACK is prerequisite, not inferred from IPC focus.
                    key_offset = len(events(term_log))
                    run('xdotool', 'key', 'b')
                    wait(lambda: key_received(events(term_log)[key_offset:], 48), 'native terminal receives b')
                    pending[kind + '-before'] = capture.grab()
                    term_offset, bg_offset = len(events(term_log)), len(events(bg_log))
                    started, finished = hotkey()
                    case.update(key_start=started, key_finish=finished)
                    first_frame, focus_row, focus_observed = first_capture_then_focus(
                        capture.grab, lambda: native_row(msg('get_windows'), term_pid))
                    case['focus_observation_seconds'] = focus_observed-started
                    dispatch_bound = max(finished, focus_observed)-started
                    check(not focus_row['is_focused'], kind+': terminal focus remains after hide')
                    check(focus_observed-started <= .2, kind+': focus observation exceeded 200ms')
                    # Input probe during exit, without forcibly changing compositor focus.
                    deadline = started + 1.15
                    for index in range(240):
                        if index == 0:
                            begin, image, end = first_frame
                        else:
                            begin = time.monotonic()
                            image = capture.grab()
                            end = time.monotonic()
                        name = f'{kind}-{index:03}'
                        pending[name] = image
                        rect = X11.overlap_during_capture(term, bg, begin-started, end-started, dispatch_bound)
                        sample = {'seconds': end-started, 'capture_start': begin-started, 'png': name+'.png',
                                  'rect': rect, 'checked': False}
                        if rect and (rect[2]-rect[0])*(rect[3]-rect[1]) >= 400:
                            area = (rect[2]-rect[0])*(rect[3]-rect[1])
                            sample.update(checked=True, red_fraction=X11.color_pixels(image, 'term', rect)/area)
                            check(sample['red_fraction'] > .9, f'{kind}: occluded exit frame {index}')
                        case['frames'].append(sample)
                        if index == 0:
                            # Do not stop sampling pixels while xdotool sleeps
                            # between key transitions in the short PiP overlap.
                            input_probe = spawn(['xdotool', 'key', 'c'])
                        if end >= deadline:
                            break
                        time.sleep(.008)
                    check(input_probe.wait(timeout=3) == 0, kind+': input probe failed')
                    horizon = X11.overlap_horizon(term, bg, dispatch_bound)
                    case['horizon'] = horizon
                    try:
                        X11.assert_full_coverage(case['frames'], horizon, kind)
                    except AssertionError as error:
                        check(False, str(error))
                    term_events, bg_events = events(term_log)[term_offset:], events(bg_log)[bg_offset:]
                    case.update(term_events=term_events, background_events=bg_events)
                    check(any(row[2] == 'keyboard_leave' for row in term_events), kind+': no terminal keyboard leave')
                    check(not key_received(term_events, 46), kind+': hidden terminal received c')
                    check(key_received(bg_events, 46), kind+': background did not receive c during hide')
                    # Keep full-frame scans out of the short PiP sampling window.
                    # Count the same captured images after reading the input log.
                    for frame in case['frames']:
                        saved = pending[frame['png'].removesuffix('.png')]
                        frame['total_term_pixels'] = X11.color_pixels(saved, 'term')
                    check(case['frames'][-1]['total_term_pixels'] < 40, kind+': terminal remains after completion')
                    click_offset = len(events(bg_log))
                    run('xdotool', 'mousemove', '--window', outer, bg['x']+bg['w']//2, bg['y']+bg['h']//2)
                    run('xdotool', 'click', '1')
                    wait(lambda: any(row[2] == 'button' for row in events(bg_log)[click_offset:]), 'native background pointer ACK')
                    case['pointer_ack_after_hide'] = events(bg_log)[click_offset:]
                    if kind == 'floating':
                        # Separate input trial: click where the terminal is visibly
                        # still sliding, but must already be ineligible for input.
                        hotkey(); time.sleep(1.2)
                        input_term = native_row(msg('get_windows'), term_pid)
                        input_bg = native_row(msg('get_windows'), background.pid)
                        region = X11.overlap_during_capture(input_term, input_bg, 0, .3)
                        assert region, 'no conservative visible region for pointer trial'
                        point = ((region[0]+region[2])//2, (region[1]+region[3])//2)
                        enter_offset = len(events(term_log))
                        run('xdotool', 'mousemove', '--window', outer, 2, 2)
                        run('xdotool', 'mousemove', '--window', outer, *point)
                        wait(lambda: any(row[2] == 'pointer_enter' for row in events(term_log)[enter_offset:]),
                             'terminal pointer focus before hiding')
                        toff, boff = len(events(term_log)), len(events(bg_log))
                        input_start, _ = hotkey()
                        # Deliberately do not move the pointer: hiding must retarget
                        # a stationary pointer, not rely on a later motion event.
                        run('xdotool', 'click', '1')
                        wait(lambda: any(row[2] == 'button' for row in events(bg_log)[boff:]),
                             'background pointer during terminal exit', timeout=.3)
                        input_elapsed = time.monotonic()-input_start
                        check(input_elapsed <= .3, 'pointer delivery was too late to prove exit-time handoff')
                        check(not any(row[2] == 'button' for row in events(term_log)[toff:]),
                              'hidden terminal received pointer button during exit')
                        case['pointer_during_hide'] = {'point': point, 'elapsed': input_elapsed,
                            'terminal_events': events(term_log)[toff:], 'background_events': events(bg_log)[boff:]}
                        pending['floating-pointer-during-hide'] = capture.grab()
                        time.sleep(1.2)
                    # Actual rapid hide/show reversal and native delivery after settle.
                    hotkey(); time.sleep(1.2)
                    hotkey(); time.sleep(.18); hotkey(); time.sleep(1.2)
                    offset = len(events(term_log))
                    run('xdotool', 'key', 'd')
                    wait(lambda: key_received(events(term_log)[offset:], 32), 'native key after reversal')
                    pending[kind+'-reversed'] = capture.grab()
                    case['reversal_key_received'] = True
                except Exception as error:
                    case['error'] = str(error)
                    report['failures'].append(kind+': '+str(error))
                    if not args.diagnose:
                        raise
                finally:
                    if background.poll() is None:
                        os.killpg(background.pid, signal.SIGTERM)
                        background.wait(timeout=5)
                    for name, image in pending.items():
                        image.save(output / (name+'.png'))
                    pending.clear()
                if report['failures'] and not args.diagnose:
                    break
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
    def test_cursor_in_old_rectangle_does_not_prove_fullscreen_coverage(self):
        from PIL import Image
        image = Image.new("RGB", (160, 96), "#2020ef")
        image.paste("#ff00ff", (57, 43, 81, 61))
        self.assertTrue(fullscreen_cursor_matches(image, 64, 48, (7, 5)))
        for point in ((80, 0), (80, 95), (0, 48), (159, 48), (107, 37)):
            with self.subTest(point=point):
                stale = image.copy()
                stale.putpixel(point, (0, 0, 0))
                self.assertTrue(cursor_region_matches(stale, 64, 48, (7, 5)))
                self.assertFalse(fullscreen_cursor_matches(stale, 64, 48, (7, 5)))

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
