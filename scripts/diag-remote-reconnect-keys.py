#!/usr/bin/env python3
"""Exercise the native connection hub against a private relay and two owned Xvfb servers."""
import argparse
import json
import os
import re
import runpy
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from Xlib import X, display as xdisplay, protocol
from Xlib.ext import xtest

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-relay.py')))
launch, stop, wait_for = (helpers[key] for key in ('launch', 'stop', 'wait_for'))


def pc_modifiers(server, level_five):
    # Stock PC virtual keys in xkeyboard-config 2.35 and 2.41. Keep physical
    # bindings identical, regardless of which version the CI image ships.
    server.change_keyboard_mapping(203, [(0xfe11 if level_five else 0xff7e, 0), (0, 0xffe9)])
    modifiers = [[50, 62], [66], [37, 105], [64, 108, 205], [77], [],
                 [133, 134, 206, 207], [92]]
    if level_five:
        modifiers[3].append(204)
    modifiers[5 if level_five else 7].append(203)
    assert server.set_modifier_mapping(modifiers) == X.MappingSuccess
    server.sync()


def run(binary, work, screenshots, jwm):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'), XDG_CONFIG_HOME=str(work / 'config'))
    with ExitStack() as stack:
        source_x, source = launch()
        stack.callback(stop, source_x)
        viewer_x, env['DISPLAY'] = launch()
        stack.callback(stop, viewer_x)
        screen = xdisplay.Display(env['DISPLAY'])
        stack.callback(screen.close)
        desktop = xdisplay.Display(source)
        stack.callback(desktop.close)
        pc_modifiers(desktop, level_five=False)
        pc_modifiers(screen, level_five=True)
        # A spare key is bound only on the viewer at connection time.
        desktop.change_keyboard_mapping(210, [(0, 0)])
        screen.change_keyboard_mapping(210, [(ord('x'), ord('X'))])
        desktop.sync()
        screen.sync()

        def cmd(*args):
            return subprocess.run(args, env=env, capture_output=True, check=True,
                                  text=True, timeout=15).stdout.strip()

        def send(*args):
            return cmd('xdotool', *args)

        def start(name, *args, on=env['DISPLAY']):
            log_file = stack.enter_context((work / name).open('wb'))
            process = subprocess.Popen([binary, *args], env=env | {'DISPLAY': on},
                                       stdin=subprocess.DEVNULL, stderr=log_file)
            stack.callback(stop, process)
            return process

        def log(name):
            return (work / name).read_text(errors='replace')

        def dialog(title='Remote Control'):
            def focused():
                try:
                    win = send('getwindowfocus', '-f')
                    return win if send('getwindowname', win) == title else None
                except subprocess.CalledProcessError:
                    return None
            return wait_for(title, focused, picker)

        def snapshot(window, name):
            if screenshots:
                time.sleep(.12)
                cmd('import', '-window', window, str(screenshots / f'{name}.png'))

        def filtered_options(name):
            # F5 can complete after the query. F2 has no effect until a
            # saved row is present. Verify which computer was targeted.
            def open_when_ready():
                try:
                    title = send('getwindowname', send('getwindowfocus', '-f'))
                except subprocess.CalledProcessError:
                    return False
                if title == 'Remote Control':
                    send('key', 'F2')
                    return False
                if title.startswith('Options · '):
                    assert title == f'Options · {name}', title
                    return True
                return False
            wait_for(f'filtered options for {name}', open_when_ready, picker, host)
            dialog(f'Options · {name}')
            send('key', 'Escape')
            return dialog()

        def close_viewer():
            def visible():
                try:
                    return send('search', '--onlyvisible', '--name', 'JWM Remote')
                except subprocess.CalledProcessError:
                    return None
            win = wait_for('visible viewer', visible, picker)
            viewer = screen.create_resource_object('window', int(win))
            viewer.send_event(protocol.event.ClientMessage(
                window=viewer, client_type=screen.intern_atom('WM_PROTOCOLS'),
                data=(32, [screen.intern_atom('WM_DELETE_WINDOW'), 0, 0, 0, 0])))
            screen.sync()
            assert picker.wait(timeout=12) == 0

        config = work / 'config/jwm'
        if jwm:
            cmd(jwm, '--gen-config')
            template = config / 'config_x11.toml'
            template.write_text(re.sub(r'^ui_theme = ".*"$', 'ui_theme = "glass-dark"',
                                       template.read_text(), count=1, flags=re.MULTILINE))

        keys = config / 'remote'
        keys.mkdir(mode=0o700, parents=True)
        (keys / 'hosts').mkdir(mode=0o700)
        desk, access = keys / 'hosts/Desk.key', keys / 'relay.key'
        for path in (desk, access, keys / 'hosts/Laptop.key'):
            cmd(binary, 'keygen', '--output', path)
        relay = start('relay', 'relay', '--listen', '127.0.0.1:0', '--relay-key-file', access)
        endpoint = wait_for('listener', lambda: re.search(r'relay listening on (\S+)', log('relay')), relay)[1]
        setup = keys / 'relay.toml'
        setup.write_text(f'address = "{endpoint}"\n')
        setup.chmod(0o600)
        route = ['--relay', f'Desk@{endpoint}', '--key-file', desk, '--relay-key-file', access]
        host = start('host', 'host', '--capture-source', 'root', '--allow-input',
                     '--allow-clipboard', *route, on=source)
        wait_for('registration', lambda: 'registered at relay' in log('host'), host)
        cmd(binary, 'profile', 'init')
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', '--grab-input', '--clipboard', *route)
        original = cmd(binary, 'profile', 'show', 'studio')
        # Reproduce a still-held launcher shortcut. The new window must wait
        # for the initiating grab to be released, including on an older WM.
        assert screen.screen().root.grab_keyboard(
            False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime) == X.GrabSuccess
        picker = start('hub', 'pick')
        wait_for('mapped hub', lambda: any(w.get_wm_name() == 'Remote Control'
                 for w in screen.screen().root.query_tree().children), picker)
        time.sleep(.15)
        screen.ungrab_keyboard(X.CurrentTime)
        screen.sync()
        win = dialog()
        # The first known ID is already saved under another name. Only Laptop is offered.
        send('key', 'ctrl+n')
        snapshot(dialog('Connection type'), 'add')
        send('key', 'Return')
        dialog('Name this connection')
        send('key', 'Return')
        win = dialog()
        added = json.loads(cmd(binary, 'profile', 'show', 'Laptop'))
        assert added['connection']['target'] == f'Laptop@{endpoint}'
        assert not added['viewer']['clipboard']
        send('key', 'F5')
        time.sleep(.6)
        snapshot(win, 'status')
        assert log('host').count('registered at relay') == 1 and 'connected;' not in log('hub')
        # Saved names and details can match in any order. Only the actual
        # registered desktop is online, although both relay routes respond.
        send('type', 'CLIP via:relay is:online stu')
        filtered_options('studio')
        # Reopening starts with no registration data. Keep the filter live
        # while F5 completes, and verify the target before making any edits.
        send('type', 'is:offline relay')
        send('key', 'F5')
        filtered_options('Laptop')
        send('type', 'is:unknown laptop')
        win = filtered_options('Laptop')
        assert cmd(binary, 'profile', 'show', 'studio') == original
        assert log('host').count('registered at relay') == 1 and 'connected;' not in log('hub')
        # Single click selects a different computer without connecting.
        h = screen.create_resource_object('window', int(win)).get_geometry().height
        send('mousemove', '--window', win, '110', '282', 'click', '1',
             'mousemove', '--window', win, '600', str(h - 33), 'click', '1')
        dialog('Options · Laptop')
        send('key', 'Escape')
        win = dialog()

        # F2 runs on the same event loop after the edit. Polling "profile show"
        # here instead would take the exclusive directory lock away from the writer.
        def check_preset(quality):
            send('key', 'F2')
            dialog('Options · Laptop')
            expected = added | {'viewer': added['viewer'] | {'quality': quality}}
            assert json.loads(cmd(binary, 'profile', 'show', 'Laptop')) == expected
            assert cmd(binary, 'profile', 'show', 'studio') == original
            send('key', 'Escape')
            return dialog()

        # Exercise both keyboard navigation and an arrow on an unselected row.
        assert 'quality' not in added['viewer']
        send('key', 'Down', 'Right')
        win = check_preset('economy')
        send('mousemove', '--window', win, '985', '282', 'click', '1')
        win = check_preset('balanced')
        # A failed Connect returns to a usable list.
        send('key', 'Down')
        send('mousemove', '--window', win, '930', str(h - 33), 'click', '1')
        snapshot(dialog('Connection failed'), 'offline')
        send('key', 'Return')
        win = dialog()
        send('key', 'Tab', 'Tab')
        snapshot(win, 'tools')
        send('type', 'laptop')
        send('key', 'F2')
        dialog('Options · Laptop')
        send('key', 'Down', 'Return')
        dialog('Rename connection')
        send('key', 'ctrl+u')
        send('type', 'travel')
        send('key', 'Return')
        dialog()
        assert cmd(binary, 'profile', 'list').splitlines() == ['studio', 'travel']
        for remove in (False, True):
            send('type', 'travel')
            send('key', 'F2')
            dialog('Options · travel')
            send('key', 'End', 'Return')
            confirm = dialog('Remove saved connection?')
            send('mousemove', '--window', confirm, '790', '255', 'mousedown', '1',
                 'mousemove', '--window', confirm, '60', '50', 'mouseup', '1')
            dialog('Remove saved connection?')
            if remove:
                send('key', 'Tab')
            send('key', 'Return')
            dialog()
            assert ('travel' in cmd(binary, 'profile', 'list')) != remove
            assert (keys / 'hosts/Laptop.key').is_file()
        # Reject a stale choice even when the new target has the same name.
        cmd(binary, 'profile', 'remove', 'studio')
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', '--view-only', *route)
        send('key', 'Return')
        dialog('Remote Control needs attention')
        send('key', 'Return')
        dialog()
        cmd(binary, 'profile', 'remove', 'studio')
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', '--grab-input', '--clipboard', *route)
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        picker = start('preview', 'pick')
        dialog()
        send('type', 'absent')
        send('key', 'Escape', 'ctrl+Return')
        wait_for('preview', lambda: 'connected; view-only; clipboard off' in log('preview'), picker, host)
        close_viewer()
        # A normal connection immediately afterwards retains the original permissions.
        wait_for('second registration', lambda: log('host').count('registered at relay') >= 2, host)
        src_root = desktop.screen().root
        src_root.change_attributes(background_pixel=0x2468bc)
        src_root.clear_area()
        desktop.sync()
        picker = start('control', 'pick')
        win = dialog()
        send('mousemove', '--window', win, '110', '210', 'click', '--repeat', '2', '--delay', '100', '1')
        wait_for('control', lambda: 'connected; keyboard + pointer; clipboard ' in log('control'),
                 picker, host)
        assert 'clipboard off' not in log('control')
        # Exercise the actual grab and XTEST edges, not just the mode label.
        viewer = send('search', '--onlyvisible', '--name', 'JWM Remote')
        surface = screen.create_resource_object('window', int(viewer))
        def captured():
            sample = surface.get_image(160, 120, 1, 1, X.ZPixmap, 0xffffff).data
            order = 'little' if screen.display.info.image_byte_order == X.LSBFirst else 'big'
            pixel = int.from_bytes(sample, order)
            return all(abs((pixel >> n & 255) - (0x2468bc >> n & 255)) <= 12
                       for n in (0, 8, 16))

        wait_for('actual first host frame', captured, picker, host)
        before = src_root.query_pointer()
        send('windowfocus', '--sync', viewer, 'mousemove', '--window', viewer,
             '320', '200', 'click', '1', 'mousemove', '--window', viewer, '100', '100')
        def host_moved():
            cur = src_root.query_pointer()
            if abs(cur.root_x - before.root_x) + abs(cur.root_y - before.root_y) > 30:
                return (cur.root_x, cur.root_y)

        actual = wait_for('host pointer moved', host_moved, picker, host)
        assert send('getwindowfocus', '-f') == viewer
        print(json.dumps(dict(receipt='picker-synthetic-presentation-and-pointer-ready',
                              before=[before.root_x,before.root_y],actual=actual)), flush=True)

        def held(code):
            return bool(desktop.query_keymap()[code // 8] & (1 << (code % 8)))

        def observe_press(label, sequence, expected):
            send(*sequence)
            try:
                deadline = time.monotonic() + 1.2
                host_keys = []
                while time.monotonic() < deadline:
                    host_keys = [code for code in (38, 50) if held(code)]
                    if host_keys == expected:
                        break
                    time.sleep(.025)
                viewer_bits = screen.query_keymap()
                viewer_keys = [code for code in (38,50)
                               if viewer_bits[code//8] & (1 << (code % 8))]
                assert viewer_keys == expected and send('getwindowfocus','-f') == viewer
                assert picker.poll() is None and host.poll() is None
                delivered = host_keys == expected
                print(json.dumps(dict(receipt=label, expected=expected,
                                      viewer=viewer_keys, host=host_keys, delivered=delivered)),
                      flush=True)
                return delivered
            finally:
                send('keyup','a','keyup','Shift_L')
                wait_for('remote key releases', lambda: not held(38) and not held(50), picker, host)

        def keyboard_status(phase):
            control = log('control').lower()
            server = log('host').lower()
            title = send('getwindowname', viewer).lower()
            print(json.dumps(dict(
                receipt='picker-keyboard-status', phase=phase,
                title_reports_keyboard='keyboard' in title,
                title_reports_input_released='input released' in title,
                title_reports_seamless='seamless:' in title or 'leave image to release' in title,
                client_failed_local_keyboard_grab='could not grab viewer keyboard' in control,
                client_failed_local_pointer_grab='could not grab viewer pointer' in control,
                client_sees_keymap_changed='keyboard mapping changed' in control,
                host_had_full_input='screen + pointer + keyboard' in server,
                host_reports_keymap_mismatch='peer x11 keymap differs' in server,
                host_reports_x11_keymap_error='could not verify the host x11 keymap' in server,
                host_reports_dynamic_keyboard_mapping_change='host keyboard mapping changed' in server,
                host_reports_keyboard_verification_failure='host could not verify keyboard input' in server,
                host_reports_input_receiver_fault='input receiver stopped:' in server,
            )), flush=True)

        keyboard_status('before')
        first = observe_press('picker-first-combo', ['keydown','Shift_L','keydown','a'], [38,50])
        single = observe_press('picker-plain-a', ['keydown','a'], [38])
        shift = observe_press('picker-shift-alone', ['keydown','Shift_L'], [50])
        again = observe_press('picker-combo-after-plain', ['keydown','Shift_L','keydown','a'], [38,50])
        keyboard_status('after')
        assert first and single and shift and again, "picker keyboard did not deliver all expected presses"
        # A typing tool can bind the spare on the host. It must neither
        # interrupt control nor turn the spare into a remotely usable key.
        desktop.change_keyboard_mapping(210, [(0xff1b, 0)])
        desktop.sync()
        xtest.fake_input(screen, X.KeyPress, 210)
        screen.sync()
        send('keydown', 'Shift_L')
        wait_for('control after spare binding', lambda: held(50), picker, host)
        assert not held(210)
        xtest.fake_input(screen, X.KeyRelease, 210)
        screen.sync()
        send('keyup', 'Shift_L')
        wait_for('final release', lambda: not held(50), picker, host)
        close_viewer()
        # A real remap must fail with either modifier convention. Only the
        # next explicit connection tries the alternate, then clears the hint.
        hints = work / 'state/jwm/remote-peers/x11-pc-compat.json'
        assert not hints.exists()
        desktop.change_keyboard_mapping(210, [(0, 0)])
        original_y = desktop.get_keyboard_mapping(29, 1)
        desktop.change_keyboard_mapping(29, desktop.get_keyboard_mapping(52, 1))
        desktop.sync()
        for registration, name, targets in [(3, 'remap', [f'relay:Desk@{endpoint}']),
                                            (4, 'remap-again', [])]:
            wait_for('host ready', lambda: log('host').count('registered at relay') >= registration, host)
            picker = start(name, 'pick')
            dialog()
            send('key', 'Return')
            wait_for('keyboard disabled', lambda: 'connected; pointer only;' in log(name), picker, host)
            wait_for('hint after first frame', lambda: hints.exists() and
                     [p['target'] for p in json.loads(hints.read_text())['peers']] == targets,
                     picker, host)
            if targets:
                cached = hints.read_bytes()
            close_viewer()
        # An upgraded host with the same PC convention as the viewer should
        # accept the old alternate offer without a pointer-only session.
        desktop.change_keyboard_mapping(29, original_y)
        pc_modifiers(desktop, level_five=True)
        hints.write_bytes(cached)
        wait_for('upgraded host', lambda: log('host').count('registered at relay') >= 5, host)
        picker = start('upgraded', 'pick')
        dialog()
        send('key', 'Return')
        wait_for('cached keyboard', lambda: 'connected; keyboard + pointer;' in log('upgraded'),
                 picker, host)
        close_viewer()
        assert cmd(binary, 'profile', 'show', 'studio') == original
        # A misleading profile name and a shared TCP endpoint must not turn
        # a direct route into a relay route. Only open Options, never connect.
        cmd(binary, 'profile', 'save', 'relay-box', '--', 'connect', endpoint,
            '--key-file', desk, '--view-only')
        picker = start('routes', 'pick')
        dialog()
        send('type', 'in:tools')
        send('key', 'F2', 'ctrl+u')
        send('type', 'via:LAN in:saved')
        filtered_options('relay-box')
        send('type', 'in:recent')
        send('key', 'F2', 'Escape')
        send('type', 'via:relay')
        filtered_options('studio')
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        cmd(binary, 'profile', 'remove', 'relay-box')
        # The smallest supported monitor still has a reachable row and footer.
        cmd('xrandr', '--setmonitor', 'SMALL', '320/86x240/64+0+0', 'screen')
        send('mousemove', '100', '100')
        picker = start('small', 'pick')
        win = dialog()
        geometry = screen.create_resource_object('window', int(win)).get_geometry()
        assert (geometry.width, geometry.height) == (320, 240)
        # The last token of a long query stays visible next to the clear button.
        send('type', '--delay', '65' if screenshots else '12', 'via:relay is:unknown in:saved studio')
        snapshot(win, 'compact-filter')
        # Even when arrows do not fit, the preset stays editable and visible.
        send('key', 'Right', 'F2')
        dialog('Options · studio')
        expected = json.loads(original)
        expected['viewer']['quality'] = 'economy'
        assert json.loads(cmd(binary, 'profile', 'show', 'studio')) == expected
        send('key', 'Escape')
        snapshot(dialog(), 'compact')
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        print('Quick add, status, search, safe edits, view-only connection and small screen passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--screenshots', type=Path)
    parser.add_argument('--jwm', type=Path, help='generate a complete dark JWM config fixture')
    args = parser.parse_args()
    if args.screenshots:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='jwm-remote-hub-') as name:
        run(args.binary.resolve(), Path(name), args.screenshots, args.jwm)
