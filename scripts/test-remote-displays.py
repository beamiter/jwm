#!/usr/bin/env python3
"""Exercise display grants, switching and retention on two private X servers."""
import argparse
import os
import re
import runpy
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from Xlib import X, display as xdisplay, protocol

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-relay.py')))
launch, stop, wait_for = (helpers[key] for key in ('launch', 'stop', 'wait_for'))


def run(binary, work, screenshots, jwm):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'), XDG_CONFIG_HOME=str(work / 'config'))
    with ExitStack() as stack:
        source_x, source = launch()
        stack.callback(stop, source_x)
        viewer_x, display = launch()
        stack.callback(stop, viewer_x)
        origin = xdisplay.Display(source)
        screen = xdisplay.Display(display)
        stack.callback(origin.close)
        stack.callback(screen.close)

        def cmd(*args, on=display):
            return subprocess.run(args, env=env | {'DISPLAY': on}, capture_output=True,
                                  check=True, text=True, timeout=15).stdout.strip()

        def send(*args):
            return cmd('xdotool', *args)

        def start(name, *args, on=display):
            stderr = stack.enter_context((work / f'{name}.log').open('wb'))
            process = subprocess.Popen([binary, *args], env=env | {'DISPLAY': on},
                                       stdin=subprocess.DEVNULL, stderr=stderr)
            stack.callback(stop, process)
            return process

        def log(name):
            return (work / f'{name}.log').read_text(errors='replace')

        def snapshot(window, name):
            if screenshots:
                cmd('import', '-window', window, str(screenshots / f'{name}.png'))

        if jwm:
            cmd(jwm, '--gen-config')
            config = work / 'config/jwm/config_x11.toml'
            config.write_text(re.sub(r'^ui_theme = ".*"$', 'ui_theme = "glass-dark"',
                                     config.read_text(), count=1, flags=re.MULTILINE))

        cmd('xrandr', '--setmonitor', 'LEFT', '640/170x800/210+0+0', 'screen', on=source)
        cmd('xrandr', '--setmonitor', 'RIGHT', '640/170x800/210+640+0', 'none', on=source)
        root = origin.screen().root
        root.change_attributes(event_mask=X.ButtonPressMask)
        for x, color in [(0, 0x185899), (640, 0x9e3529)]:
            root.fill_rectangle(root.create_gc(foreground=color), x, 0, 640, 800)
        origin.sync()
        desk, access = work / 'desk.key', work / 'relay.key'
        for path in (desk, access):
            cmd(binary, 'keygen', '--output', path)
        relay = start('relay', 'relay', '--listen', '127.0.0.1:0', '--relay-key-file', access)
        endpoint = wait_for('listener', lambda: re.search(r'relay listening on (\S+)', log('relay')), relay)[1]
        route = ['--relay', f'Desk@{endpoint}', '--key-file', desk, '--relay-key-file', access]
        host = start('host', 'host', '--share-all-monitors', '--capture-source', 'root',
                     '--allow-input', *route, on=source)

        def connect(name, session, mode, host_name='host'):
            wait_for('registration', lambda: log(host_name).count('registered at relay') >= session, host)
            seamless = ['--seamless-input=click'] if mode == '--grab-input' else []
            client = start(name, 'connect', mode, *seamless, '--jpeg', '--window-size', '640x480', *route)
            wait_for('connected', lambda: 'connected;' in log(name), host, client)
            window = send('search', '--onlyvisible', '--name', 'JWM Remote')
            send('windowfocus', '--sync', window)
            return client, window, screen.create_resource_object('window', int(window))

        def expect(label):
            wait_for(label, lambda: f' | source {label}' in send('getwindowname', win), host, client)
            if label in ('LEFT', 'RIGHT'):
                def matches():
                    pixel = surface.get_image(240, 260, 1, 1, X.ZPixmap, 0xffffff).data
                    red, blue = pixel[2], pixel[0]
                    return blue > red + 50 if label == 'LEFT' else red > blue + 50
                wait_for('display pixels', matches, host, client)

        def close():
            message = protocol.event.ClientMessage(window=surface, client_type=screen.intern_atom('WM_PROTOCOLS'),
                                                   data=(32, [screen.intern_atom('WM_DELETE_WINDOW'), 0, 0, 0, 0]))
            surface.send_event(message)
            screen.sync()
            assert client.wait(timeout=12) == 0

        def menu():
            send('mousemove', '--window', win, str(surface.get_geometry().width // 2), '2', 'sleep', '0.1', 'click', '1')
            wait_for('display menu', lambda: any(c.get_attributes().map_state == X.IsViewable
                     and c.get_geometry().height > 100 for c in surface.query_tree().children), host, client)

        def held(code):
            return bool(origin.query_keymap()[code // 8] & (1 << (code % 8)))

        def cycle_once(chord, code, state, label):
            send('keydown', chord)
            expect(label)
            # Reproduce core X11 autorepeat after the new source is ready,
            # independently of the server's repeat delay.
            for kind, mask in [(protocol.event.KeyRelease, X.KeyReleaseMask),
                               (protocol.event.KeyPress, X.KeyPressMask)]:
                surface.send_event(kind(time=123, root=screen.screen().root, window=surface,
                                        child=X.NONE, root_x=320, root_y=250, event_x=320,
                                        event_y=250, state=state, same_screen=1, detail=code),
                                   event_mask=mask)
            screen.sync()
            send('keyup', chord)
            time.sleep(.25)
            assert f' | source {label}' in send('getwindowname', win), 'shortcut repeated'

        client, win, surface = connect('controller', 1, '--grab-input')
        expect('LEFT')
        wait_for('control tab', lambda: surface.query_tree().children, host, client)
        send('mousemove', '--window', win, '320', '250', 'click', '1')
        wait_for('remote click', lambda: origin.pending_events(), host, client)
        while origin.pending_events():
            origin.next_event()
        send('keydown', 'Shift_L', 'keydown', 'a')
        wait_for('held Shift+A', lambda: held(50) and held(38), host, client)
        menu()
        wait_for('released Shift+A', lambda: not held(50) and not held(38), host, client)
        send('keyup', 'a', 'keyup', 'Shift_L')
        snapshot(win, 'Displays')
        send('mousemove', '--window', win, '300', '96', 'mousedown', '1',
             'mousemove', '--window', win, '300', '58', 'mouseup', '1')
        expect('LEFT')
        send('mousemove', '--window', win, '300', '96', 'click', '1')
        expect('RIGHT')
        origin.sync()
        while origin.pending_events():
            assert origin.next_event().type != X.ButtonPress, 'menu click sent to remote desktop'
        send('mousemove', '--window', win, '320', '250', 'click', '1', 'keydown', 'Control_L')
        wait_for('keyboard on second display', lambda: held(37), host, client)
        send('keyup', 'Control_L')
        wait_for('released Control', lambda: not held(37), host, client)
        cycle_once('super+shift+r', 27, X.Mod4Mask | X.ShiftMask, 'Whole desktop')
        snapshot(win, 'Combined')
        cycle_once('ctrl+super+shift+F12', 96, X.ControlMask | X.Mod4Mask | X.ShiftMask, 'LEFT')
        # Releasing the shortcuts must make both keys usable normally again.
        send('mousemove', '--window', win, '320', '250', 'click', '1', 'keydown', 'r', 'keydown', 'F12')
        wait_for('plain r and F12', lambda: held(27) and held(96), host, client)
        send('keyup', 'F12', 'keyup', 'r')
        wait_for('released r and F12', lambda: not held(27) and not held(96), host, client)
        menu()
        send('key', 'Down', 'Return')
        expect('RIGHT')
        close()
        client, win, surface = connect('returning', 2, '--view-only')
        expect('RIGHT')
        send('windowsize', '--sync', win, '260', '145')
        menu()
        snapshot(win, 'Compact')
        send('key', 'End', 'Return')
        expect('Whole desktop')
        close()
        print('Two-screen relay, local clicks, drag cancellation, both shortcuts, restore and compact view passed.')

        # Reuse the same route with a narrower grant. The previous whole-desktop
        # preference must never override the host's decision.
        stop(host)
        host = start('restricted', 'host', '--monitor', 'LEFT', '--capture-source', 'root',
                     *route, on=source)
        client, win, surface = connect('single', 1, '--view-only', 'restricted')
        expect('LEFT')
        send('key', 'super+shift+r')
        wait_for('single-display hint', lambda: any(c.get_attributes().map_state == X.IsViewable
                 and c.get_geometry().height == 68 for c in surface.query_tree().children), host, client)
        snapshot(win, 'Single')
        expect('LEFT')
        close()
        print('A restricted host overrides saved whole-desktop preferences and explains why.')

        # The picker may update only this disposable service. Never call real systemctl.
        bin_dir = work / 'bin'
        bin_dir.mkdir()
        fake = bin_dir / 'systemctl'
        fake.write_text("""#!/bin/sh
echo "$@" >> "$HOME/systemctl.log"
if [ "$2" = try-restart ] && [ -f "$HOME/fail-once" ]; then
    rm "$HOME/fail-once"
    exit 1
fi
""")
        fake.chmod(0o700)
        env.update(PATH=f'{bin_dir}:{env["PATH"]}')
        cmd(binary, 'autostart', 'install', '--no-enable', '--', *route, '--allow-input', '--monitor', 'LEFT', on=source)
        unit = work / 'config/systemd/user/jwm-remote-host.service'
        original = unit.read_text()
        picker = start('picker', 'pick', on=source)

        def dialog(label):
            def focused():
                try:
                    window = cmd('xdotool', 'getwindowfocus', '-f', on=source)
                    return window if cmd('xdotool', 'getwindowname', window, on=source) == label else None
                except subprocess.CalledProcessError:
                    return None  # The picker replaces the window between steps.
            window = wait_for(label, focused, picker)
            snapshot_on_source = screenshots and label in ('Shared displays', 'Change shared displays?')
            if snapshot_on_source:
                cmd('import', '-window', window, str(screenshots / f'{label}.png'), on=source)

        for action in ('cancel', 'restart failure', 'apply'):
            dialog('Remote Control')
            cmd('xdotool', 'type', 'shared displays', on=source)
            cmd('xdotool', 'key', 'Return', on=source)
            dialog('Shared displays')
            cmd('xdotool', 'key', 'Down', 'Return', on=source)
            dialog('Change shared displays?')
            if action == 'cancel':
                cmd('xdotool', 'key', 'Return', on=source)
                dialog('Remote Control')
                assert unit.read_text() == original and not (work / 'systemctl.log').exists()
                continue
            if action == 'restart failure':
                (work / 'fail-once').touch()
            cmd('xdotool', 'key', 'Tab', 'Return', on=source)
            if action == 'restart failure':
                dialog('Could not change shared displays')
                assert unit.read_text() == original and not (work / 'fail-once').exists()
                cmd('xdotool', 'key', 'Return', on=source)
        dialog('Shared displays saved')
        assert unit.read_text() == original.replace('"--monitor" "LEFT" ', '').replace(
            '"--display" "auto"', '"--display" "auto" "--share-all-monitors"')
        assert (work / 'systemctl.log').read_text().splitlines() == [
            '--user daemon-reload', '--user try-restart jwm-remote-host.service'] * 3
        print('Host picker cancellation, rollback, confirmation and non-display settings passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--screenshots', type=Path)
    parser.add_argument('--jwm', type=Path, help='generate a private dark JWM configuration')
    args = parser.parse_args()
    if args.screenshots:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='jwm-test-displays-') as name:
        try:
            run(args.binary.resolve(), Path(name), args.screenshots, args.jwm)
        except Exception:
            for log in Path(name).glob('*.log'):
                print(log.name, log.read_text(errors='replace')[-1000:])
            raise
