#!/usr/bin/env python3
"""Exercise controller invitation, enrollment and consent on private X servers."""
import argparse
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from Xlib import X, Xatom, display as xdisplay


def main(binary, work, shots, jwm, previous):
    stack = ExitStack()
    protected = [secrets.token_hex(10)]
    password = protected[0]
    fake = work / 'bin'
    fake.mkdir()
    systemctl = fake / 'systemctl'
    systemctl.write_text('''#!/bin/sh
echo "$@" >> "$HOME/systemctl.log"
if [ "$2" = "enable" ] && [ -f "$HOME/deny-enable" ]; then exit 1; fi
if [ "$2" = "disable" ] && [ -f "$HOME/deny-disable" ]; then exit 1; fi
exit 0
''')
    systemctl.chmod(0o700)

    def home(name, screen=None, theme='glass'):
        root = work / name
        config = root / '.config'
        (config / 'jwm').mkdir(parents=True, exist_ok=True)
        for folder in ('run', 'Downloads'):
            (root / folder).mkdir(mode=0o700, exist_ok=True)
        env = {k: v for k, v in os.environ.items()
               if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
               and not k.startswith('JWM_')}
        env.update(HOME=str(root), XDG_CONFIG_HOME=str(config), XDG_STATE_HOME=str(root / 'state'),
                   XDG_RUNTIME_DIR=str(root / 'run'), XDG_CACHE_HOME=str(root / 'cache'),
                   XDG_SESSION_TYPE='x11', XDG_CURRENT_DESKTOP='test-x11',
                   PATH=str(fake) + ':' + env['PATH'],
                   DBUS_SESSION_BUS_ADDRESS='unix:path=' + str(root / 'no-systemd'))
        if jwm and screen:
            subprocess.run([jwm, '--gen-config'], env=env, check=True, timeout=15, capture_output=True)
            template = config / 'jwm' / 'config_x11.toml'
            template.write_text(re.sub(r'^ui_theme = ".*"$', f'ui_theme = "{theme}"',
                                       template.read_text(), count=1, flags=re.MULTILINE))
        if screen:
            server = start(env, 'Xvfb', '-displayfd', '1', '-screen', '0', screen,
                           '-nolisten', 'tcp', '-noreset')
            display = server.stdout.readline().strip()
            assert display.isdigit()
            env['DISPLAY'] = ':' + display
        return env

    def stop(process):
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=8)

    def start(env, *args, output=subprocess.PIPE):
        process = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=output, stderr=subprocess.PIPE,
                                   env=env, text=True)
        stack.callback(stop, process)
        return process

    def safe(log):
        assert not any(key in log for key in protected), 'a secret appeared in diagnostic output'

    def cli(env, *args, phrase=None, ok=True, private=False, executable=binary):
        result = subprocess.run([executable, *args], input=phrase, text=True, capture_output=True,
                                env=env, timeout=35)
        safe(result.stderr)
        if not private:
            safe(result.stdout)
            assert 'jwmr1-' not in result.stdout
        assert (result.returncode == 0) == ok, (args, result.stderr)
        return result.stdout if ok else result.stderr

    def keys(env):
        return Path(env['XDG_CONFIG_HOME']) / 'jwm' / 'remote'

    def send(*args, value=None, on=None):
        return subprocess.run(['xdotool', *args], env=on or current, input=value, text=True,
                              capture_output=True, check=True, timeout=10).stdout.strip()

    def wait(description, predicate, timeout=22):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            result = predicate()
            if result:
                return result
            time.sleep(.07)
        raise TimeoutError(description)

    def dialog(title):
        def found():
            assert picker.poll() is None, 'picker unexpectedly exited'
            try:
                if title == 'Desktop sharing':
                    return send('search', '--onlyvisible', '--name', '^Desktop sharing( - |$)')
                window = send('getwindowfocus', '-f')
                return window if send('getwindowname', window) == title else None
            except subprocess.CalledProcessError:
                return None

        def capture(window, name):
            if shots:
                # The window is mapped before the first frame is uploaded.
                time.sleep(.09)
                subprocess.run(['import', '-window', window, str(shots / (name + '.png'))],
                               env=current, check=True, timeout=10)

        try:
            window = wait(title, found)
        except TimeoutError:
            window = send('getwindowfocus', '-f')
            capture(window, 'failure')
            raise AssertionError((title, 'unexpected window', send('getwindowname', window))) from None
        capture(window, title)
        if shots and current is source and title == 'Set up a computer' and not (shots / 'Controller.png').exists():
            capture(window, 'Controller')
        return window

    def enter(value):
        send('type', '--delay', '9', '--file', '-', value=value)
        send('key', 'Return')

    def accept(title, *actions):
        dialog(title)
        send('key', *actions, 'Return')

    def setup(*actions):
        dialog('Remote Control')
        send('key', 'ctrl+j')
        accept('Set up a computer', *actions)

    def close():
        dialog('Remote Control')
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        safe(picker.stderr.read())

    with stack:
        source = home('controller', '1280x800x24')
        target = home('desktop', '640x480x24', 'glass-dark')
        key = Path(source['HOME']) / 'Downloads/relay.key'
        cli(source, 'keygen', '--output', key)
        protected.append(key.read_text().strip())
        relay = start(source, binary, 'relay', '--relay-key-file', key, '--listen', '127.0.0.1:0')
        endpoint = re.search(r'relay listening on (127\.0\.0\.1:\d+)', relay.stderr.readline())[1]
        current = source
        picker = start(source, binary, 'pick')
        setup('Home')
        dialog('Relay address · host or host:port')
        enter(endpoint)
        accept('Select the relay server key')
        accept('Use this relay key?', 'Tab')
        dialog('New desktop ID · e.g. office-pc')
        enter('office/pc')
        accept('Check the value')
        dialog('New desktop ID · e.g. office-pc')
        send('key', 'ctrl+u')
        enter('office.pc')
        accept('Connection name on this computer')
        accept('How to connect')
        dialog('Protect invitation')
        enter(password)
        dialog('Confirm passphrase')
        enter(password)
        accept('Invitation saved')
        close()
        invite, = (Path(source['HOME']) / 'Downloads').glob('*.jwminvite')
        desktop = keys(source) / 'hosts' / 'office.pc.key'
        protected.append(desktop.read_text().strip())
        assert (keys(source) / 'relay.key').read_bytes() == key.read_bytes()
        assert invite.stat().st_mode & 0o777 == 0o600
        assert not any(s.encode() in invite.read_bytes() for s in [*protected, endpoint, 'office.pc'])
        profile = json.loads(cli(source, 'profile', 'show', 'office-pc'))
        assert profile['viewer']['view_only'] and not profile['viewer']['clipboard']
        assert profile['connection']['key_file'] == str(desktop)
        dest = Path(target['HOME']) / 'Downloads' / invite.name
        shutil.copyfile(invite, dest)
        current = target
        # A stale session environment must not substitute for the actual WM.
        target['XDG_CURRENT_DESKTOP'] = 'JWM'
        picker = start(target, binary, 'pick')
        for confirm in [False, True]:
            setup()
            accept('Join as a desktop')
            dialog('Unlock invitation')
            if not confirm:
                enter('wrong-passphrase')
                accept('Could not unlock invitation', 'Tab')
                dialog('Unlock invitation')
            enter(password)
            if not confirm:
                accept('Join this desktop?')
                dialog('Remote Control')
                assert not keys(target).exists()
                continue
            accept('Join this desktop?', 'Tab')
            accept('Desktop joined')
            dialog('Remote Control')
        for filename, original in [('relay.key', key), ('desktop.key', desktop)]:
            path = keys(target) / filename
            assert path.read_bytes() == original.read_bytes()
            assert path.stat().st_mode & 0o777 == 0o600
        unit = Path(target['XDG_CONFIG_HOME']) / 'systemd/user/jwm-remote-host.service'
        assert not unit.exists()

        def status(controller=source):
            return cli(controller, 'doctor', '--relay', 'office.pc')

        def once(*confirm):
            setup()
            accept('Share this desktop', 'Down')
            accept('Desktop access')
            accept('Share one session?', *confirm)

        once()
        dialog('Remote Control')
        assert 'no host registered' in status()
        setup()
        accept('Share this desktop', 'Down')
        accept('Desktop access', 'End')
        accept('Sharing options', 'Down')
        accept('Share clipboard', 'Down')
        accept('Clipboard direction')
        accept('Sharing options', 'End')
        accept('Share one session?')  # customization is not consent
        dialog('Remote Control')
        assert 'no host registered' in status()
        # With keyboard/mouse and file copies enabled, even a single
        # monitor can be shared as one fixed desktop. The extra choice
        # must still lead to a separate, cancel-by-default review.
        for screen in ('Home', 'End'):
            setup()
            accept('Share this desktop', 'Down')
            accept('Desktop access', 'End')
            # Toggling input reopens a dialog with the same title.
            dialog('Sharing options')
            send('key', '--delay', '200', 'Return', 'Down', 'Return')
            accept('Share clipboard', 'End')
            accept('Clipboard direction', 'End')
            accept('Sharing options', 'End')
            accept('Choose what to share', screen)
            accept('Share one session?')
            dialog('Remote Control')
            assert 'no host registered' in status()
        once('Tab')
        strip = dialog('Desktop sharing')
        wait('waiting', lambda: 'host online (waiting' in status())
        wait('waiting strip', lambda: 'Waiting for viewer' in send('getwindowname', strip))
        stop(relay)
        wait('unavailable relay strip', lambda: 'Reconnecting' in send('getwindowname', strip))
        relay = start(source, binary, 'relay', '--relay-key-file', key, '--listen', endpoint)
        assert endpoint in relay.stderr.readline()
        wait('re-registered strip', lambda: 'Waiting for viewer' in send('getwindowname', strip))
        assert 'host online (waiting' in status()
        send('mousemove', '--window', strip, '315', '35', 'click', '1')
        dialog('Remote Control')
        wait('stopped', lambda: 'no host registered' in status())

        def view_once(controller, *, both_ways=False):
            if both_ways:
                setup()
                accept('Share this desktop', 'Down')
                accept('Desktop access', 'Down', 'Down', 'Down')
                accept('Share one session?', 'Tab')
            else:
                once('Tab')
            strip = dialog('Desktop sharing')
            wait('waiting', lambda: 'host online (waiting' in status(controller))
            wait('registered desktop strip', lambda: 'Waiting for viewer' in send('getwindowname', strip))
            events = work / 'viewer.jsonl'
            with events.open('w') as output:
                flags = ['--clipboard'] if both_ways else []
                viewer = start(controller, binary, 'session', '--relay', 'office.pc', '--jpeg', *flags, output=output)
                frame = wait('first desktop frame', lambda: next((
                    data for data in (json.loads(row) for row in events.read_text().splitlines() if row.endswith('}'))
                    if data.get('state') == 'viewing' and data.get('catalog')), None))
                if both_ways:
                    assert frame['clipboard'] == {'mode': 'text-images', 'direction': 'both',
                                                  'file_limit_bytes': '0', 'transfer': None}
                else:
                    assert frame['clipboard']['mode'] is None
                assert 'host online (busy' in status(controller)
                access = 'No input · Copies both ways' if both_ways else 'View only'
                wait('read-only viewer strip', lambda:
                     'Viewer connected - ' + access in send('getwindowname', strip))
                viewer.stdin.write('{"command":"disconnect","request":1}\n')
                viewer.stdin.flush()
                assert viewer.wait(timeout=10) == 0
            dialog('Remote Control')
            wait('one session only', lambda: 'no host registered' in status(controller))

        view_once(source)
        view_once(source, both_ways=True)
        # A non-JWM X11 login can share once, but its graphical-session.target
        # alone cannot provide JWM's display discovery for future logins.
        setup()
        accept('Share this desktop', 'End')
        accept('Automatic sharing unavailable')
        assert not unit.exists()
        close()
        target.pop('XDG_CURRENT_DESKTOP')
        # Simulate the EWMH identity published by both JWM X11 backends.
        x11 = xdisplay.Display(target['DISPLAY'])
        stack.callback(x11.close)
        root = x11.screen().root
        wm = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
        check = x11.intern_atom('_NET_SUPPORTING_WM_CHECK')
        for window in (root, wm):
            window.change_property(check, Xatom.WINDOW, 32, [wm.id])
        wm.change_property(x11.intern_atom('_NET_WM_NAME'), x11.intern_atom('UTF8_STRING'), 8, b'jwm')
        x11.sync()

        def automatic(*confirm):
            setup()
            accept('Share this desktop', 'End')
            accept('Desktop access', 'Down')
            accept('Enable automatic sharing?', *confirm)

        if sys.platform.startswith('linux'):
            # Replace the executable atomically while its old picker is open.
            # Linux reports the previous inode as "... (deleted)".
            installed, staged = work / 'jwm-remote', work / 'staged'
            shutil.copy2(binary, installed)
            picker = start(target, installed, 'pick')
            dialog('Remote Control')
            shutil.copy2(binary, staged)
            staged.replace(installed)
            once('Tab')
            accept('Could not set up a computer')
            assert 'no host registered' in status()
            automatic('Tab')
            dialog('Could not set up a computer')
            assert not unit.exists(), 'created an autostart pointing to the deleted executable'
            cli(target, 'autostart', 'install', '--no-enable', executable=installed)
            original = unit.read_bytes()
            send('key', 'Return')
            dialog('Remote Control')
            send('type', 'shared displays')
            send('key', 'Return')
            accept('Shared displays', 'Down')
            accept('Could not change shared displays')
            assert unit.read_bytes() == original
            close()
            # Also replace the helper while the user is reviewing the change.
            picker = start(target, installed, 'pick')
            dialog('Remote Control')
            send('type', 'shared displays')
            send('key', 'Return')
            accept('Shared displays', 'Down')
            dialog('Change shared displays?')
            shutil.copy2(binary, staged)
            staged.replace(installed)
            send('key', 'Tab', 'Return')
            accept('Could not change shared displays')
            assert unit.read_bytes() == original
            assert 'try-restart' not in (Path(target['HOME']) / 'systemctl.log').read_text()
            close()
            unit.unlink()
        picker = start(target, binary, 'pick')
        automatic()
        dialog('Remote Control')
        assert not unit.exists()
        denied = Path(target['HOME']) / 'deny-enable'
        denied.touch()
        automatic('Tab')
        accept('Could not set up a computer')
        assert not unit.exists(), 'activation failure left a new service file'
        denied.unlink()
        automatic('Tab')
        accept('Automatic sharing enabled')
        assert '"--display" "auto-single"' in unit.read_text()
        assert '--allow-input' in unit.read_text() and '--allow-clipboard' not in unit.read_text()
        assert '--allow-audio' not in unit.read_text() and '--lan-listen' not in unit.read_text()
        assert '--monitor=' in unit.read_text() and '--once' not in unit.read_text()
        safe(unit.read_text())
        denied = Path(target['HOME']) / 'deny-disable'
        denied.touch()
        setup('End')
        accept('Turn off background sharing?', 'Tab')
        accept('Could not set up a computer')
        assert unit.exists(), 'lost service settings when systemd refused to stop'
        denied.unlink()

        # A bad default must never strand a previously enabled service.
        # No new permissions or credentials can be issued via this menu.
        config = keys(target) / 'relay.toml'
        original_config, generated = config.read_bytes(), unit.read_bytes()
        broken = b'address = [\n'
        config.write_bytes(broken)
        calls = Path(target['HOME']) / 'systemctl.log'
        before = calls.read_text()
        setup('Home')
        accept('Could not set up a computer')
        setup('End')
        accept('Turn off background sharing?')
        dialog('Remote Control')
        assert unit.read_bytes() == generated and calls.read_text() == before

        # A custom unit, or a drop-in appearing during confirmation, must
        # never be stopped, disabled or deleted by the recovery action.
        for custom in [b'[Service]\nExecStart=/bin/true\n',
                       re.sub(rb'ExecStart="[^"]+"', b'ExecStart="/bin/other"', generated)]:
            unit.write_bytes(custom)
            send('key', 'ctrl+j')
            accept('Could not set up a computer')
            dialog('Remote Control')
            assert unit.read_bytes() == custom
        unit.write_bytes(generated)
        setup('End')
        dialog('Turn off background sharing?')
        drop_in = unit.with_name(unit.name + '.d')
        drop_in.mkdir()
        send('key', 'Tab', 'Return')
        accept('Could not set up a computer')
        assert unit.read_bytes() == generated and calls.read_text() == before
        drop_in.rmdir()

        setup('End')
        accept('Turn off background sharing?', 'Tab')
        accept('Automatic sharing off')
        assert not unit.exists() and config.read_bytes() == broken
        config.write_bytes(original_config)
        # Also cover a CLI-generated service with explicit paths when its
        # default relay.key has gone missing since installation.
        access = keys(target) / 'relay.key'
        cli(target, 'autostart', 'install', '--no-enable', '--', '--relay', 'office.pc@' + endpoint,
            '--relay-key-file', access, '--key-file', keys(target) / 'desktop.key')
        held = access.with_suffix('.held')
        access.rename(held)
        setup('End')
        accept('Turn off background sharing?', 'Tab')
        accept('Automatic sharing off')
        assert not unit.exists() and not access.exists()
        assert calls.read_text()[len(before):].splitlines() == [
            '--user disable --now jwm-remote-host.service', '--user daemon-reload'] * 2
        held.rename(access)

        # A custom background host can share sound and files independently
        # of keyboard access. This login uses a fake systemd manager.
        setup()
        accept('Share this desktop', 'End')
        accept('Desktop access', 'End')
        accept('Sharing options', 'Down')
        accept('Share clipboard', 'End')
        accept('Clipboard direction', 'Down')
        # The sound toggle closes and recreates a dialog with the same title.
        # XIDs can be reused; wait for destruction rather than a different ID.
        old = int(dialog('Sharing options'))
        observer = xdisplay.Display(current['DISPLAY'])
        try:
            window = observer.create_resource_object('window', old)
            window.change_attributes(event_mask=X.StructureNotifyMask)
            observer.sync()

            def old_dialog_destroyed():
                while observer.pending_events():
                    event = observer.next_event()
                    if event.type == X.DestroyNotify and event.window.id == old:
                        return True
                return False

            send('key', 'End', 'Up', 'Return')
            wait('original Sharing options window was destroyed', old_dialog_destroyed)
        finally:
            observer.close()
        accept('Sharing options', 'End')
        accept('Enable automatic sharing?', 'Tab')
        accept('Automatic sharing enabled')
        settings = unit.read_text()
        assert '--allow-audio' in settings and '--allow-clipboard' in settings
        assert '"--clipboard-mode" "all"' in settings and '"--clipboard-direction" "from-host"' in settings
        assert '--allow-input' not in settings and '--lan-listen' not in settings
        setup('End')
        accept('Turn off background sharing?', 'Tab')
        accept('Automatic sharing off')
        assert not unit.exists()

        # A lock must close both the relay registration and its picker without
        # reopening a keyboard-grabbing modal above a lock screen.
        once('Tab')
        dialog('Desktop sharing')
        wait('waiting', lambda: 'host online (waiting' in status())
        path = Path(target['XDG_RUNTIME_DIR']) / 'jwm-ipc.sock'
        with socket.socket(socket.AF_UNIX) as ipc:
            ipc.settimeout(8)
            ipc.bind(str(path))
            ipc.listen(2)
            for _ in range(2):
                with ipc.accept()[0] as peer:
                    peer.settimeout(3)
                    with peer.makefile('rb') as reader:
                        assert b'get_system_ui' in reader.readline(512)
                    peer.sendall(b'{"success":true,"data":{"active":true,"kind":"lock_screen"}}\n')
            assert picker.wait(timeout=8) == 0
        path.unlink()
        safe(picker.stderr.read())
        wait('locked', lambda: 'no host registered' in status())
        if sys.platform.startswith('linux'):
            picker = start(target, binary, 'pick')
            once('Tab')
            dialog('Desktop sharing')
            wait('registered before forced exit', lambda: 'host online (waiting' in status())
            picker.kill()
            picker.wait(timeout=5)
            wait('host closed with its parent', lambda: 'no host registered' in status())

        # CLI remains interoperable, including the legacy secret-line format.
        second = work / 'second.jwminvite'
        cli(source, 'invite', 'two', '--name', 'work', '--output', second, phrase=password)
        cli(source, 'invite', 'three', '--output', second, phrase=password, ok=False)
        cli(source, 'invite', 'three', '--name', 'work', '--output', work / 'other', phrase=password, ok=False)
        assert not (keys(source) / 'hosts/three.key').exists()
        cli(target, 'enroll', '--file', second, '--offline', phrase=password, ok=False)
        assert (keys(target) / 'desktop.key').read_bytes() == desktop.read_bytes()
        other = home('other')
        cli(other, 'enroll', '--file', second, '--offline', phrase=password)
        cli(other, 'enroll', '--file', second, '--offline', phrase=password)
        assert (keys(other) / 'desktop.key').read_bytes() == (keys(source) / 'hosts/two.key').read_bytes()
        token = cli(source, 'invite', 'office.pc', private=True)
        assert token.startswith('jwmr1-') and len(token.splitlines()) == 1
        protected.append(token.strip())
        cli(target, 'enroll', '--offline', phrase=token)
        assert json.loads(cli(source, 'profile', 'show', 'office-pc')) == profile

        # Only the selected profile moves to the new controller. Cross-use of
        # backups and desktop invitation files must fail before any writes.
        current = source
        picker = start(source, binary, 'pick')
        setup('Home')
        dialog('New desktop ID · e.g. office-pc')
        enter('office.pc')
        accept('Reuse this desktop key?')
        dialog('Remote Control')
        assert len(list((Path(source['HOME']) / 'Downloads').glob('*.jwminvite'))) == 1
        setup('Home')
        dialog('New desktop ID · e.g. office-pc')
        enter('office-pc')
        accept('Connection name on this computer')
        accept('Check the value')
        dialog('Connection name on this computer')
        send('key', 'Escape')
        assert not (keys(source) / 'hosts/office-pc.key').exists()
        setup('Home', 'Down', 'Down', 'Down')
        accept('Back up one connection')
        dialog('Back up connections')
        enter(password)
        dialog('Confirm passphrase')
        enter(password)
        accept('Backup saved')
        close()
        archive, = (Path(source['HOME']) / 'Downloads').glob('*.jwmremote')
        receiving = home('new-controller')
        receiving['DISPLAY'] = source['DISPLAY']
        assert 'desktop invite' in cli(receiving, 'restore', dest, phrase=password, ok=False)
        assert 'controller backup' in cli(receiving, 'enroll', '--file', archive, phrase=password, ok=False)
        assert not keys(receiving).exists()
        cli(receiving, 'restore', archive, '--offline', phrase=password)
        assert cli(receiving, 'profile', 'list').splitlines() == ['office-pc']
        assert (keys(receiving) / 'hosts/office.pc.key').read_bytes() == desktop.read_bytes()
        assert not (keys(receiving) / 'hosts/two.key').exists()
        assert not (keys(receiving) / 'desktop.key').exists()
        current = target
        picker = start(target, binary, 'pick')
        view_once(receiving)
        close()
        current = source

        if previous:
            old = home('legacy-controller')
            keys(old).mkdir(mode=0o700)
            shutil.copy(key, keys(old) / 'relay.key')
            legacy = cli(old, 'invite', 'legacy', '--relay', endpoint, private=True, executable=previous)
            assert legacy.startswith('jwmr1-')
            protected.append(legacy.strip())
            enrolled = home('new-desktop')
            cli(enrolled, 'enroll', '--offline', phrase=legacy)
            assert (keys(enrolled) / 'desktop.key').read_bytes() == (keys(old) / 'hosts/legacy.key').read_bytes()
            old_host = home('old-desktop')
            cli(old_host, 'enroll', phrase=token, executable=previous)
            assert (keys(old_host) / 'desktop.key').read_bytes() == desktop.read_bytes()
            old_archive = work / 'old.jwmremote'
            cli(old, 'backup', old_archive, phrase=password, executable=previous)
            restored = home('restored')
            cli(restored, 'restore', old_archive, '--offline', phrase=password)
            assert cli(restored, 'profile', 'list').splitlines() == ['legacy']
            old_receive = home('old-receive')
            cli(old_receive, 'restore', archive, '--offline', phrase=password, executable=previous)
            assert cli(old_receive, 'profile', 'list', executable=previous).splitlines() == ['office-pc']
            print('Legacy secret-line invitations and encrypted backups work in both directions.')

        # Reverse the roles under a different ID. Keep the existing desktop
        # credentials intact and explicitly grant control of two Xvfb screens.
        reverse = work / 'reverse.jwminvite'
        cli(target, 'invite', 'home', '--output', reverse, phrase=password)
        cli(source, 'enroll', '--file', reverse, '--offline', phrase=password)
        assert json.loads(cli(source, 'profile', 'show', 'office-pc')) == profile
        assert (keys(target) / 'desktop.key').read_bytes() == desktop.read_bytes()
        for name, offset, output in [('LEFT', 0, 'screen'), ('RIGHT', 640, 'none')]:
            subprocess.run(['xrandr', '--setmonitor', name, f'640/170x800/210+{offset}+0', output],
                           env=source, check=True, timeout=5, capture_output=True)
        picker = start(source, binary, 'pick')
        setup()
        accept('Share this desktop', 'Down')
        accept('Desktop access', 'Down')
        accept('Choose what to share', 'End')
        accept('Share one session?', 'Tab')
        strip = dialog('Desktop sharing')
        wait('reverse registration', lambda: 'host online (waiting' in cli(target, 'doctor', '--relay', 'home'))
        events = work / 'reverse.jsonl'

        def all_screens():
            for row in events.read_text().splitlines():
                if row.endswith('}'):
                    data = json.loads(row)
                    if data.get('state') == 'viewing' and data.get('catalog'):
                        entries = data['catalog']['entries']
                        labels = {entry['label'].split(' · ')[0] for entry in entries}
                        assert labels == {'LEFT', 'RIGHT', 'Whole desktop'}, labels
                        assert data['clipboard']['mode'] is None
                        return True

        def pointer_moved():
            result = send('getmouselocation', '--shell', on=source).splitlines()
            coordinates = dict(line.split('=', 1) for line in result)
            return int(coordinates['X']) > 100 and int(coordinates['Y']) > 100

        with events.open('w') as output:
            viewer = start(target, binary, 'session', '--relay', 'home', '--jpeg', '--control',
                           '--window-size', '480x360', output=output)
            wait('multi-display presentation', all_screens)
            wait('control viewer strip', lambda:
                 'Viewer connected - Control' in send('getwindowname', strip, on=source))
            send('mousemove', '22', '22', on=source)
            window = send('search', '--onlyvisible', '--name', 'JWM Remote', on=target)
            send('windowfocus', '--sync', window, 'mousemove', '--window', window, '240', '180',
                 'click', '1', 'mousemove', '--window', window, '260', '190', on=target)
            wait('remote pointer control', pointer_moved)
            viewer.stdin.write('{"command":"disconnect","request":1}\n')
            viewer.stdin.flush()
            assert viewer.wait(timeout=10) == 0
        close()
        # A check may outlive its cancelled UI during DNS or relay setup.
        # Hold two local handshakes open. A third must fail immediately.
        current = target
        with socket.socket() as stalled:
            stalled.bind(('127.0.0.1', 0))
            stalled.listen(16)
            port = stalled.getsockname()[1]
            config = keys(target) / 'relay.toml'
            config.write_text(f'address = "127.0.0.1:{port}"\nid = "office.pc"\n')
            picker = start(target, binary, 'pick')
            for _ in range(2):
                setup()
                dialog('Checking relay')
                send('key', 'Escape')
            setup()
            accept('Could not set up a computer')
            close()
        print('Encrypted invitation, consent, two-way relay, multi-display control, JWM lock, '
              'simulated autostart and single-connection migration passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--screenshots', type=Path)
    parser.add_argument('--jwm', type=Path, help='generate complete light and dark JWM config fixtures')
    parser.add_argument('--previous', type=Path, help='also exchange credentials with an older jwm-remote binary')
    args = parser.parse_args()
    if args.screenshots:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='jwm-remote-onboarding-') as name:
        main(args.binary.resolve(), Path(name), args.screenshots, args.jwm, args.previous)
