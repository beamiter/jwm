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
        viewer_x, env['DISPLAY'] = launch()
        stack.callback(stop, viewer_x)
        screen = xdisplay.Display(env['DISPLAY'])
        stack.callback(screen.close)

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
        # Single click selects a different computer without connecting.
        h = screen.create_resource_object('window', int(win)).get_geometry().height
        send('mousemove', '--window', win, '110', '282', 'click', '1',
             'mousemove', '--window', win, '600', str(h - 33), 'click', '1')
        dialog('Options · Laptop')
        send('key', 'Escape')
        win = dialog()
        # Diagnose this one stage only. Keep the original key sequence as a
        # control and compare just the quality fields, never profile contents.
        def qualities():
            return {
                name: json.loads(cmd(binary, 'profile', 'show', name))['viewer'].get('quality')
                for name in ('Laptop', 'studio')
            }

        before = qualities()
        old_window = win
        send('key', 'Down', 'Right')
        time.sleep(.8)
        after_original = qualities()
        print(json.dumps(dict(stage='original-arrows', window=old_window,
                              focus=send('getwindowfocus', '-f'),
                              before=before, after=after_original)), flush=True)

        send('key', 'ctrl+u')
        send('type', 'laptop')
        send('key', 'F2')
        dialog('Options · Laptop')
        send('key', 'Escape')
        explicit_window = dialog()
        send('key', 'ctrl+u')
        send('type', 'laptop')
        send('key', 'Right')
        changed = wait_for('exact filtered Laptop preset', lambda: (
            values if (values := qualities())['Laptop'] != after_original['Laptop'] else None
        ), picker)
        assert changed['studio'] == after_original['studio'], changed
        print(json.dumps(dict(stage='explicit-identity', window=explicit_window,
                              before=after_original, after=changed,
                              other_profile_unchanged=True)), flush=True)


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
