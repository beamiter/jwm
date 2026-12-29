#!/usr/bin/env python3
"""Exercise the native connection hub against a private relay and two owned Xvfb servers."""
import argparse
import json
import os
import re
import runpy
import socket
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from Xlib import X, display as xdisplay, error, protocol
from Xlib.ext import xtest

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-relay.py')))
launch, stop, wait_for = (helpers[key] for key in ('launch', 'stop', 'wait_for'))
clipboard = runpy.run_path(str(Path(__file__).with_name('test-remote-managed-clipboard.py')))


def window_title(server, xid):
    """Read the exact XID, respecting the declared X11 text encoding."""
    window = server.create_resource_object('window', int(xid))
    modern = server.intern_atom('_NET_WM_NAME')
    utf8 = server.intern_atom('UTF8_STRING')
    legacy = server.intern_atom('WM_NAME')
    string = server.intern_atom('STRING')
    try:
        for prop, expected_type, encoding in (
            (modern, utf8, 'utf-8'), (legacy, string, 'latin-1')
        ):
            value = window.get_property(prop, X.AnyPropertyType, 0, 1024)
            if value is None:
                continue
            if value.property_type != expected_type or value.format != 8 or value.bytes_after:
                raise AssertionError('Unexpected type, format or size of X11 title property')
            return bytes(value.value).decode(encoding, errors='strict')
    except error.BadWindow:
        # The focused window may vanish between focus and property queries.
        return None
    return None


def verify_title_probe(server):
    """Exercise the same probe on an owned, unmapped private-X11 window."""
    root = server.screen().root
    window = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
    modern = server.intern_atom('_NET_WM_NAME')
    utf8 = server.intern_atom('UTF8_STRING')
    legacy = server.intern_atom('WM_NAME')
    string = server.intern_atom('STRING')
    try:
        assert window_title(server, window.id) is None
        window.change_property(legacy, string, 8, 'Options · studio'.encode('latin-1'))
        assert window_title(server, window.id) == 'Options · studio'
        window.change_property(modern, utf8, 8, 'Options · Laptop'.encode('utf-8'))
        assert window_title(server, window.id) == 'Options · Laptop'
        # A malformed or wrongly typed modern property must not fall back
        # to the matching legacy title.
        window.change_property(modern, utf8, 8, b'Options \xb7 studio')
        try:
            window_title(server, window.id)
        except UnicodeDecodeError:
            pass
        else:
            raise AssertionError('Malformed UTF8_STRING accepted')
        window.change_property(modern, string, 8, b'Options')
        try:
            window_title(server, window.id)
        except AssertionError as exc:
            assert str(exc).startswith('Unexpected type')
        else:
            raise AssertionError('Mistyped modern title accepted')
        window.delete_property(modern)
        assert window_title(server, window.id) == 'Options · studio'
    finally:
        window.destroy()
        server.sync()
    assert window_title(server, window.id) is None
    print('Private X11 strict UTF8_STRING and legacy STRING title checks passed.', flush=True)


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
        verify_title_probe(screen)
        desktop = xdisplay.Display(source)
        stack.callback(desktop.close)
        pc_modifiers(desktop, level_five=False)
        pc_modifiers(screen, level_five=True)
        # A spare key is bound only on the viewer at connection time.
        desktop.change_keyboard_mapping(210, [(0, 0)])
        screen.change_keyboard_mapping(210, [(ord('x'), ord('X'))])
        # Typing tools leave private Unicode bindings in unused keycodes.
        # Both peers use the same spare with different transient characters.
        transient_code = 222
        for server, symbol in ((desktop, 0x01004e2d), (screen, 0x01006587)):
            row = (symbol, 0xffe0, 0x0100eeee, 0xffe0)
            server.change_keyboard_mapping(transient_code, [row])
            mapped = tuple(server.get_keyboard_mapping(transient_code, 1)[0])
            assert mapped[:4] == row, mapped

        def cmd(*args):
            return subprocess.run(args, env=env, capture_output=True, check=True,
                                  text=True, timeout=15).stdout.strip()

        def send(*args):
            return cmd('xdotool', *args)

        def start_process(name, command, actor_env, *, stdin=subprocess.DEVNULL):
            log_file = stack.enter_context((work / name).open('wb'))
            process = subprocess.Popen(command, env=actor_env, stdin=stdin, stderr=log_file)
            stack.callback(stop, process)
            return process

        def start(name, *args, on=env['DISPLAY']):
            return start_process(name, [binary, *args], env | {'DISPLAY': on})

        def log(name):
            return (work / name).read_text(errors='replace')

        def dialog(title='Remote Control'):
            def focused():
                try:
                    win = send('getwindowfocus', '-f')
                    return win if window_title(screen, win) == title else None
                except subprocess.CalledProcessError:
                    return None
            return wait_for(title, focused, picker)

        root = screen.screen().root

        def lock_shortcut(title='Remote Control'):
            # JWM binds Ctrl+Alt+Escape at the root and must also be able to
            # acquire an active keyboard grab independently for the idle lock.
            previous = dialog(title)
            code, mask = screen.keysym_to_keycode(0xff1b), X.ControlMask | X.Mod1Mask
            root.grab_key(code, mask, False, X.GrabModeAsync, X.GrabModeAsync)
            screen.sync()
            try:
                send('key', 'ctrl+alt+Escape')
                screen.sync()
                events = [screen.next_event() for _ in range(screen.pending_events())]
                assert any(e.type == X.KeyPress and e.detail == code for e in events), title
            finally:
                root.ungrab_key(code, mask)
                screen.sync()
            assert root.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync,
                                      X.CurrentTime) == X.GrabSuccess
            send('key', 'Return')  # Must go to the simulated lock, not the picker.
            screen.ungrab_keyboard(X.CurrentTime)
            screen.sync()
            assert dialog(title) == previous

        def snapshot(window, name):
            if screenshots:
                # Mapping and focus can precede the first paint on a cold
                # start. Wait for the accent strip and panel to differ.
                surface = screen.create_resource_object('window', int(window))

                def painted():
                    pixels = surface.get_image(0, 0, 1, 8, X.ZPixmap, 0xffffffff).data
                    return pixels[:4] != pixels[-4:]

                wait_for(f'{name} first paint', painted, picker)
                time.sleep(.12)
                cmd('import', '-window', window, str(screenshots / f'{name}.png'))

        def filtered_options(name):
            # F5 can complete after the query. F2 has no effect until a
            # saved row is present. Verify which computer was targeted.
            def open_when_ready():
                try:
                    title = window_title(screen, send('getwindowfocus', '-f'))
                except subprocess.CalledProcessError:
                    return False
                if title == 'Remote Control':
                    send('key', 'F2')
                    return False
                if title is not None and title.startswith('Options · '):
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
        desktop.screen().root.change_attributes(background_pixel=0x185899)
        desktop.screen().root.clear_area()
        desktop.sync()
        host = start('host', 'host', '--capture-source', 'root', '--allow-input',
                     '--allow-clipboard', *route, on=source)
        wait_for('registration', lambda: 'registered at relay' in log('host'), host)
        cmd(binary, 'profile', 'init')
        # A launcher that never releases its grab must leave no orphan window.
        assert root.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime) == X.GrabSuccess
        picker = start('held', 'pick')
        assert picker.wait(timeout=5) != 0 and 'acquire the keyboard' in log('held')
        assert all(w.get_wm_name() != 'Remote Control' for w in root.query_tree().children)
        screen.ungrab_keyboard(X.CurrentTime)
        screen.sync()
        # A first run has no selected destination. Offer the setup wizard
        # immediately without starting sharing or importing on its own.
        picker = start('empty', 'pick')
        snapshot(dialog(), 'first-run')
        lock_shortcut()
        send('mousemove', '640', '400')
        send('key', 'Return')
        # A focus-follows-mouse WM can process a stale crossing of the
        # empty desktop between two dialogs after the next one opens.
        wizard = dialog('Set up a computer')
        root.set_input_focus(X.RevertToParent, X.CurrentTime)
        screen.sync()
        assert dialog('Set up a computer') == wizard
        lock_shortcut('Set up a computer')
        send('key', 'Escape')
        dialog()
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        # Check both a saved window size and the automatic first window.
        studio = ['--grab-input', '--clipboard', '--window-size', '1024x640', *route]
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', *studio)
        original = cmd(binary, 'profile', 'show', 'studio')
        # Reproduce a still-held launcher shortcut. The new window must wait
        # for the initiating grab to be released, including on an older WM.
        assert screen.screen().root.grab_keyboard(
            False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime) == X.GrabSuccess
        picker = start('hub', 'pick')
        wait_for('mapped hub', lambda: any(w.get_wm_name() == 'Remote Control'
                 for w in screen.screen().root.query_tree().children), picker)
        send('key', 'alt+r', 'Return')
        time.sleep(.1)
        screen.ungrab_keyboard(X.CurrentTime)
        screen.sync()
        win = dialog()
        send('key', 'alt+Return', 'super+Return', 'ctrl+alt+Return')
        assert dialog() == win
        for key, title in [('ctrl+j', 'Set up a computer'), ('ctrl+p', 'Phone connection'),
                           ('F1', 'Remote Control guide')]:
            send('key', key)
            snapshot(dialog(title), key.replace('+', '-'))
            send('key', 'Escape')
            win = dialog()
        # Password entry remains exclusive and cancellation never starts a backup.
        send('key', 'ctrl+b')
        dialog('Back up connections')
        assert root.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync,
                                  X.CurrentTime) == X.AlreadyGrabbed
        send('key', 'Escape')
        dialog()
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
        text = cmd(binary, 'pick', '--list')
        assert text.count('Relay TCP reachable · desktop unchecked') == 2, text
        states = cmd(binary, 'pick', '--list', '--check-status')
        assert re.search(r'^studio .*Desktop: Ready', states, re.M), states
        assert re.search(r'^Laptop .*Desktop: Offline', states, re.M), states
        send('key', 'F5')
        time.sleep(.6)
        snapshot(win, 'status')
        assert log('host').count('registered at relay') == 1 and 'connected;' not in log('hub')
        # A status count is a real filter. Switching it preserves the rest
        # of the query. A single check never opens a desktop or runs SSH.
        send('type', '--delay', '95' if screenshots else '12', 'via:relay')
        send('mousemove', '--window', win, '550', '161', 'click', '1')
        send('mousemove', '--window', win, '670', '161', 'click', '1')
        snapshot(win, 'status-filter')
        send('key', 'F2')
        dialog('Options · Laptop')
        send('type', 'check connection')
        send('key', 'Return')
        snapshot(dialog('Connection check'), 'diagnosis')
        send('key', 'Return')
        dialog()
        send('type', 'is:ready')
        send('key', 'F5')
        lock_shortcut()
        filtered_options('studio')
        send('key', 'F5')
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
        # Back restores the failed computer. A change made while Retry is
        # offered must invalidate the attempt before any connection starts.
        send('key', 'F2')
        dialog('Options · Laptop')
        send('key', 'Escape')
        dialog()
        send('key', 'Return')
        dialog('Connection failed')
        cmd(binary, 'profile', 'remove', 'Laptop')
        laptop = ['--relay', f'Laptop@{endpoint}', '--key-file', keys / 'hosts/Laptop.key',
                  '--relay-key-file', access]
        cmd(binary, 'profile', 'save', 'Laptop', '--', 'connect', '--view-only', *laptop)
        send('key', 'Tab', 'Return')
        dialog('Remote Control needs attention')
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
            send('key', 'Tab')
            if not remove:
                lock_shortcut('Remove saved connection?')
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
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', *studio)
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        picker = start('preview', 'pick')
        dialog()
        send('type', 'absent')
        send('key', 'Escape', 'ctrl+Return')
        wait_for('preview', lambda: 'connected; view-only; clipboard off' in log('preview'), picker, host)
        states = cmd(binary, 'pick', '--list', '--check-status')
        assert re.search(r'^studio .*Desktop: Busy', states, re.M), states
        assert picker.poll() is None and host.poll() is None
        close_viewer()
        # A normal connection immediately afterwards retains the original permissions.
        wait_for('second registration', lambda: log('host').count('registered at relay') >= 2, host)
        picker = start('control', 'pick')
        win = dialog()
        send('mousemove', '--window', win, '110', '210', 'click', '--repeat', '2', '--delay', '100', '1')
        wait_for('control', lambda: 'connected; keyboard + pointer; clipboard ' in log('control'),
                 picker, host)
        assert 'clipboard off' not in log('control')

        def held(code):
            return bool(desktop.query_keymap()[code // 8] & (1 << (code % 8)))

        def verify_control(size, repaint=False):
            viewer = send('search', '--onlyvisible', '--name', 'JWM Remote')
            surface = screen.create_resource_object('window', int(viewer))
            geometry = surface.get_geometry()
            assert (geometry.width, geometry.height) == size

            def blue_minus_red():
                pixel = surface.get_image(500, 300, 1, 1, X.ZPixmap, 0xffffff).data
                return pixel[0] - pixel[2]

            # Click once as soon as the first desktop image is visible.
            wait_for('remote desktop pixels', lambda: blue_minus_red() > 50, picker, host)
            send('windowfocus', '--sync', viewer, 'mousemove', '--window', viewer,
                 '320', '200', 'click', '1')
            wait_for('viewer input grab', lambda: '; grabbed -' in (window_title(screen, viewer) or ''),
                     picker, host)
            xtest.fake_input(screen, X.KeyPress, transient_code)
            screen.sync()
            send('keydown', 'Shift_L', 'keydown', 'a')
            wait_for('remote Shift+A', lambda: held(50) and held(38), picker, host)
            assert not held(transient_code)
            if repaint:
                # Fitting the initial window must not look like a subsequent
                # resize that invalidates input on the next desktop frame.
                desktop.screen().root.change_attributes(background_pixel=0x9e3529)
                desktop.screen().root.clear_area()
                desktop.sync()
                wait_for('desktop redraw', lambda: blue_minus_red() < -50, picker, host)
                assert held(50) and held(38)
                assert '; grabbed -' in (window_title(screen, viewer) or '')
            xtest.fake_input(screen, X.KeyRelease, transient_code)
            screen.sync()
            send('keyup', 'a', 'keyup', 'Shift_L')
            wait_for('remote key releases', lambda: not held(38) and not held(50), picker, host)

        verify_control((1024, 640))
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
        cmd(binary, 'profile', 'save', 'auto-fit', '--', 'connect', '--grab-input', *route)
        picker = start('upgraded', 'pick')
        dialog()
        send('type', 'auto-fit')
        send('key', 'Return')
        wait_for('cached keyboard', lambda: 'connected; keyboard + pointer;' in log('upgraded'),
                 picker, host)
        verify_control((1152, 720), repaint=True)
        close_viewer()
        cmd(binary, 'profile', 'remove', 'auto-fit')
        assert cmd(binary, 'profile', 'show', 'studio') == original
        # F3 requests only new copies from this desktop for one session.
        # Enter alone cancels. The pointer action must preserve the same
        # filtered target, including after returning from the confirmation.
        wait_for('clipboard host', lambda: log('host').count('registered at relay') >= 6, host)
        cmd(binary, 'profile', 'save', 'multi-path', '--', 'connect', *route)
        multi = cmd(binary, 'profile', 'show', 'multi-path')
        picker = start('receive', 'pick')
        dialog()
        send('type', 'no-such-computer')
        send('key', 'F3', 'F4', 'ctrl+u')
        dialog()
        send('type', 'multi-path')
        send('key', 'F3')
        snapshot(dialog('Receive copies here?'), 'receive-review')
        send('key', 'Return')
        win = dialog()
        assert 'connected;' not in log('receive')
        assert cmd(binary, 'profile', 'show', 'multi-path') == multi
        snapshot(win, 'receive-hub')
        h = screen.create_resource_object('window', int(win)).get_geometry().height
        send('mousemove', '--window', win, '498', str(h - 33), 'click', '1')
        dialog('Receive copies here?')
        send('key', 'Tab', 'Return')
        wait_for('receive only', lambda: 'clipboard text + images, from host' in log('receive'),
                 picker, host)
        close_viewer()
        assert cmd(binary, 'profile', 'show', 'multi-path') == multi
        assert cmd(binary, 'profile', 'show', 'studio') == original
        # A saved computer with sharing off can request both directions
        # once. Cancel by default, then approve via the matching button.
        wait_for('two-way host', lambda: log('host').count('registered at relay') >= 7, host)
        picker = start('two-way', 'pick')
        dialog()
        send('type', 'multi-path')
        send('key', 'F4')
        snapshot(dialog('Share copies both ways?'), 'two-way-review')
        send('key', 'Return')
        win = dialog()
        assert 'connected;' not in log('two-way')
        assert cmd(binary, 'profile', 'show', 'multi-path') == multi
        remote = clipboard['Selection']('remote', source, env, start_process)
        local = clipboard['Selection']('local', env['DISPLAY'], env, start_process)
        initial = '连接前复制 📋\n'.encode()
        initial_owner = local.copy(initial)
        send('mousemove', '--window', win, '350', str(h - 33), 'click', '1')
        dialog('Share copies both ways?')
        send('key', 'Tab', 'Return')
        wait_for('two-way clipboard', lambda: 'clipboard text + images, both ways' in log('two-way'),
                 picker, host)
        wait_for('initial viewer copy', lambda: remote.paste() == initial, picker, host, initial_owner)

        def copy_png(sender, receiver):
            owner = sender.copy(clipboard['PNG'], 'image/png')
            wait_for(receiver.side + ' exact PNG paste',
                     lambda: receiver.paste('image/png') == clipboard['PNG'], picker, host, owner)

        copy_png(remote, local)
        clipboard['check_copies'](remote, local, (host, picker), 'both', 'text-images')
        copy_png(local, remote)
        close_viewer()
        assert cmd(binary, 'profile', 'show', 'multi-path') == multi
        assert cmd(binary, 'profile', 'show', 'studio') == original
        # Settings reached through the unified Devices view keep display,
        # credentials, quality and permissions unrelated to this change.
        picker = start('devices', 'pick')
        dialog()
        for action in ('network route', 'clipboard'):
            send('key', 'ctrl+d')
            devices = dialog('Devices')
            if action == 'network route':
                # A nonmatching category must not activate a tool. Returning
                # to Computers retains both search words and the real row ID.
                send('type', '--delay', '95' if screenshots else '12', 'path MULTI')
                send('key', '--delay', '150' if screenshots else '12',
                     'Tab', 'Tab', 'Return', 'shift+Tab')
                snapshot(devices, 'device-search')
            else:
                # Esc clears a search before dismissing the device list.
                send('type', 'no-such-computer')
                send('key', 'Escape')
                send('type', 'multi-path')
            send('key', 'Return')
            dialog('Options · multi-path')
            send('type', action)
            send('key', 'Return')
            if action == 'network route':
                dialog('Network route')
                send('key', 'Down', 'Return')
                dialog('Private desktop IPv4 address or IP:port')
                send('type', '192.168.10.90')
                send('key', 'Return')
                dialog('Change network route?')
            else:
                dialog('Share clipboard')
                send('key', 'Down', 'Return')
                dialog('Clipboard direction')
                send('key', 'Return')
                dialog('Change clipboard sharing?')
            send('key', 'Tab', 'Return')
            dialog()
        selected = json.loads(cmd(binary, 'profile', 'show', 'multi-path'))
        assert selected['connection']['prefer_lan'] == '192.168.10.90:48221'
        assert selected['viewer']['clipboard_mode'] == 'text'
        assert selected['viewer']['clipboard_direction'] == 'to-host'
        assert selected['viewer']['clipboard']
        send('key', 'ctrl+d')
        dialog('Devices')
        send('type', 'multi-path')
        send('key', 'Return')
        dialog('Options · multi-path')
        send('type', 'connect with options')
        send('key', 'Return')
        dialog('Connection options')
        send('key', 'End', 'Return')
        dialog('Connect with options?')
        send('key', 'Return')  # default is Cancel
        dialog()
        assert json.loads(cmd(binary, 'profile', 'show', 'multi-path')) == selected
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        cmd(binary, 'profile', 'remove', 'multi-path')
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
        # An unresponsive relay must not freeze the window, hold a keyboard
        # grab or keep an exclusive profile lock during a connection check.
        with socket.socket() as stalled:
            stalled.bind(('127.0.0.1', 0))
            stalled.listen()
            # More stalled IDs than workers ahead of healthy IDs. Ensure peers
            # sharing a responsive server still receive a timely status.
            for n in range(6):
                cmd(binary, 'profile', 'save', f'slow{n}', '--', 'connect', '--relay',
                    f'A{n}@127.0.0.1:{stalled.getsockname()[1]}', '--relay-key-file', access,
                    '--key-file', desk)
                cmd(binary, 'profile', 'save', f'other{n}', '--', 'connect', '--relay',
                    f'Z{n}@{endpoint}', '--relay-key-file', access, '--key-file', desk)
            states = cmd(binary, 'pick', '--list', '--check-status')
            assert states.count('Desktop: Offline') == 6 and states.count('Desktop: Ready') == 1, states
            assert states.count('Desktop: Unverified') == 6, states
            picker = start('progress', 'pick')
            win = dialog()
            send('key', 'F5', 'F5', 'F5')
            send('type', 'is:offline other5')
            filtered_options('other5')
            for cancel in ('Escape', 'click', 'lock'):
                dialog()
                send('type', 'slow0')
                send('key', 'F2')
                dialog('Options · slow0')
                send('key', 'Down', 'Down', 'Return')
                progress = dialog('Checking connection')
                assert screen.screen().root.grab_keyboard(
                    False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime) == X.GrabSuccess
                screen.ungrab_keyboard(X.CurrentTime)
                screen.sync()
                assert cmd(binary, 'profile', 'show', 'slow0')
                if cancel == 'click':
                    send('mousemove', '--window', progress, '500', '257', 'click', '1')
                elif cancel == 'lock':
                    # The progress window must relinquish focus and the chooser
                    # must not reopen when JWM locks during a network wait.
                    path = work / 'jwm-ipc.sock'
                    with socket.socket(socket.AF_UNIX) as ipc:
                        ipc.settimeout(5)
                        ipc.bind(str(path))
                        ipc.listen(2)
                        for _ in range(2):
                            with ipc.accept()[0] as peer:
                                peer.settimeout(2)
                                with peer.makefile('rb') as request:
                                    assert b'get_system_ui' in request.readline(512)
                                peer.sendall(b'{"success":true,"data":{"active":true,"kind":"lock_screen"}}\n')
                        assert picker.wait(timeout=5) == 0
                    path.unlink()
                else:
                    send('key', 'Escape')
            for n in range(6):
                cmd(binary, 'profile', 'remove', f'slow{n}')
                cmd(binary, 'profile', 'remove', f'other{n}')
        # Retry after the remote host comes online. It must keep the original
        # one-session view-only restriction even though this profile allows input.
        cmd(binary, 'profile', 'save', 'retry-laptop', '--', 'connect', '--grab-input',
            '--clipboard', *laptop)
        picker = start('retry', 'pick')
        dialog()
        send('type', 'retry-laptop')
        send('key', 'ctrl+Return')
        dialog('Connection failed')
        returning = start('laptop-host', 'host', '--capture-source', 'root', '--allow-input',
                          '--allow-clipboard', *laptop, on=source)
        wait_for('laptop registration', lambda: 'registered at relay' in log('laptop-host'), returning)
        send('key', 'Tab', 'Return')
        wait_for('view-only retry', lambda: 'connected; view-only; clipboard off' in log('retry'),
                 picker, returning)
        close_viewer()
        assert json.loads(cmd(binary, 'profile', 'show', 'retry-laptop'))['viewer']['clipboard']
        cmd(binary, 'profile', 'remove', 'retry-laptop')
        # A real login stalled before authentication must give control back
        # to the picker on Esc, without waiting for the handshake timeout.
        with socket.socket() as stalled:
            stalled.bind(('127.0.0.1', 0))
            stalled.listen()
            stalled.settimeout(3)
            cmd(binary, 'profile', 'save', 'slow-login', '--', 'connect', '--view-only',
                '--key-file', desk, f'127.0.0.1:{stalled.getsockname()[1]}')
            picker = start('login', 'pick')
            dialog()
            send('type', 'slow-login')
            send('key', 'Return')
            progress = dialog('Connecting')
            snapshot(progress, 'connecting')
            assert cmd(binary, 'profile', 'show', 'slow-login')
            with stalled.accept()[0] as peer:
                peer.settimeout(2)
                send('key', 'Escape')
                # The client can have sent the initial handshake message.
                while peer.recv(4096):
                    pass
            dialog()
            send('key', 'Escape')
            assert picker.wait(timeout=5) == 0
            assert 'connected;' not in log('login')
            cmd(binary, 'profile', 'remove', 'slow-login')
        # A narrow laptop has room for two header shortcuts. Leave setup
        # and phone visible and keep all other tools available by keyboard.
        cmd('xrandr', '--setmonitor', 'MEDIUM', '640/172x480/128+0+0', 'screen')
        send('mousemove', '100', '100')
        picker = start('medium', 'pick')
        for x, title in [('292', 'Set up a computer'), ('450', 'Phone connection')]:
            win = dialog()
            geometry = screen.create_resource_object('window', int(win)).get_geometry()
            assert (geometry.width, geometry.height) == (592, 416)
            send('mousemove', '--window', win, x, '34', 'click', '1')
            dialog(title)
            send('key', 'Escape')
        win = dialog()
        send('key', 'F5')
        snapshot(win, 'medium')
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        cmd('xrandr', '--delmonitor', 'MEDIUM')
        # The smallest supported monitor still has a reachable row and footer.
        cmd('xrandr', '--setmonitor', 'SMALL', '320/86x240/64+0+0', 'screen')
        send('mousemove', '100', '100')
        picker = start('small', 'pick')
        win = dialog()
        geometry = screen.create_resource_object('window', int(win)).get_geometry()
        assert (geometry.width, geometry.height) == (320, 240)
        # F4 also works on compact displays without the pointer button.
        send('key', 'F4')
        snapshot(dialog('Share copies both ways?'), 'compact-two-way')
        send('key', 'Escape')
        dialog()
        send('key', 'F1')
        guide = dialog('Remote Control guide')
        send('mousemove', '--window', guide, '150', '110', 'click', '5', 'key', 'Page_Down')
        snapshot(guide, 'compact-guide')
        send('key', 'Escape')
        win = dialog()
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
        print('Hub shortcuts, status filters, diagnostics, retry, receive-only and two-way clipboard, safe edits, viewer and compact layout passed.')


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
