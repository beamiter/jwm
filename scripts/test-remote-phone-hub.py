#!/usr/bin/env python3
"""Drive the phone sharing wizard and stop controls on an owned Xvfb.

Requires Xvfb, xdotool and xrandr. Uses a temporary home, disposable key, and
loopback-only relay. No ambient display or public service is contacted.
"""
import argparse
from contextlib import ExitStack, closing
import errno
import http.client
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import ssl
import subprocess
import tempfile

phone = runpy.run_path(str(Path(__file__).with_name('test-remote-phone.py')))
launch, require, stop, wait_for = (phone[name] for name in ('launch', 'require', 'stop', 'wait_for'))


def run(binary, work):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'XAUTHORITY',
                        'DBUS_SESSION_BUS_ADDRESS', 'SESSION_MANAGER')
           and not k.startswith('JWM_REMOTE_')}
    config = work / 'config'
    remote = config / 'jwm' / 'remote'
    remote.mkdir(parents=True, mode=0o700)
    with ExitStack() as cleanup:
        server, display = launch()
        cleanup.callback(stop, server)
        env.update(HOME=str(work), DISPLAY=display, LC_ALL='C', XDG_SESSION_TYPE='x11',
                   XDG_CONFIG_HOME=str(config), XDG_RUNTIME_DIR=str(work),
                   XDG_STATE_HOME=str(work / 'state'), XDG_CACHE_HOME=str(work / 'cache'))

        def start(log, *args):
            child = subprocess.Popen([binary, *args], env=env, stdin=subprocess.DEVNULL,
                                     stdout=cleanup.enter_context(log.open('wb')), stderr=subprocess.STDOUT)
            cleanup.callback(stop, child)
            return child

        def xdo(*args):
            require(server.poll() is None, 'owned X server exited')
            return subprocess.run(['xdotool', *args], env=env, capture_output=True, check=True,
                                  timeout=5, text=True).stdout.strip()

        def dialog(actor, title):
            def ready():
                try:
                    if title == 'Share with phone':
                        # The status window does not grab the keyboard.
                        return xdo('search', '--onlyvisible', '--name', '^Share with phone$')
                    window = xdo('getwindowfocus', '-f')
                    return window if xdo('getwindowname', window) == title else None
                except subprocess.CalledProcessError:
                    return None  # The picker replaces its window on each step.
            return wait_for(title, ready, actor, server)

        key = remote / 'relay.key'
        subprocess.run([binary, 'keygen', '--output', key], env=env,
                       check=True, timeout=5, stdout=subprocess.DEVNULL)
        # The GUI never prints its HTTPS address. Reserve a known port until
        # the relay's control listener has its own independent port.
        relay_log = work / 'relay.log'
        with socket.socket() as reserve:
            reserve.bind(('127.0.0.1', 0))
            public = reserve.getsockname()
            authority = f'{public[0]}:{public[1]}'
            relay = start(relay_log, 'relay', '--listen', '127.0.0.1:0', '--relay-key-file', key,
                          '--phone-id', 'home', '--phone-listen', authority)
            endpoint = wait_for('relay startup', lambda: re.search(
                r'relay listening on (127\.0\.0\.1:\d+)', relay_log.read_text()), relay)[1]

        def closed():
            with socket.socket() as probe:
                probe.settimeout(1)
                return probe.connect_ex(public) == errno.ECONNREFUSED

        defaults = remote / 'relay.toml'
        original = f'address = "{endpoint}"\nid = "home"\n'
        defaults.write_text(original)
        defaults.chmod(0o600)
        hub_log = work / 'hub.log'
        picker = start(hub_log, 'pick')
        for action in ('test-unknown', 'test-cancel', 'test-ok', 'cancel', 'control', 'view', 'lock',
                       'cancel-display', 'left'):
            dialog(picker, 'Remote Control')
            testing = action.startswith('test-')
            if action == 'cancel-display':
                # Exercise both single-display and multiple-display paths on
                # the same owned X server. Never alter the ambient desktop.
                for name, offset, output in [('LEFT', 0, 'screen'), ('RIGHT', 640, 'none')]:
                    require(server.poll() is None, 'owned X server exited')
                    subprocess.run(['xrandr', '--setmonitor', name, f'640/170x800/210+{offset}+0', output],
                                   env=env, check=True, timeout=5, capture_output=True)
            if testing:
                xdo('key', 'ctrl+p')
            else:
                xdo('type', 'phone')
                xdo('key', 'Return')
            dialog(picker, 'Phone connection')
            if testing:
                xdo('type', 'test phone relay')
                xdo('key', 'Return')
            else:
                xdo('key', 'Down', 'Return')
            dialog(picker, 'Phone relay ID or ID@HOST[:PORT]')
            if action == 'test-unknown':
                xdo('key', 'ctrl+u')
                xdo('type', 'other')
            if action == 'control':
                # Correct a bad value without starting the wizard again.
                xdo('key', 'slash', 'Return')
                dialog(picker, 'Check phone settings')
                xdo('key', 'Return')
                dialog(picker, 'Phone relay ID or ID@HOST[:PORT]')
                xdo('key', 'ctrl+u')
                xdo('type', f'home@{endpoint}')
            xdo('key', 'Return')
            for label in ('Relay key file', 'Public host for the phone'):
                dialog(picker, label)
                if label == 'Public host for the phone' and action == 'test-cancel':
                    # The second address accepts TCP but never forwards to
                    # the relay. Esc must close the client *and* registration.
                    stalled = cleanup.enter_context(socket.socket())
                    stalled.bind(('127.0.0.2', public[1]))
                    stalled.listen()
                    stalled.settimeout(4)
                    xdo('key', 'ctrl+u')
                    xdo('type', '127.0.0.2')
                xdo('key', 'Return')
            if testing:
                if action == 'test-cancel':
                    with stalled.accept()[0] as peer:
                        dialog(picker, 'Test phone relay')
                        xdo('key', 'Escape')
                        peer.settimeout(2)
                        require(peer.recv(1) == b'', 'cancel left the HTTPS test socket open')
                else:
                    dialog(picker, 'Phone relay test passed' if action == 'test-ok' else 'Phone relay test failed')
                wait_for('test released the phone port', closed, picker, relay, server)
                require(not (remote / 'phones').exists(), 'test created a pairing directory')
                require(defaults.read_text() == original, 'phone test changed the desktop relay settings')
                windows = xdo('search', '--onlyvisible', '--name', '.*').splitlines()
                require(all(xdo('getwindowname', w) != 'Share with phone' for w in windows),
                        'test started the sharing window')
                if action != 'test-cancel':
                    xdo('key', 'Return')
                continue
            if action in ('cancel-display', 'left'):
                dialog(picker, 'Phone display')
                require(closed(), 'phone port opened before monitor selection')
                if action == 'cancel-display':
                    xdo('key', 'Escape')
                    dialog(picker, 'Remote Control')
                    require(closed(), 'cancelling monitor selection started phone sharing')
                    continue
                xdo('type', 'left')
                xdo('key', 'Return')
            dialog(picker, 'Phone permissions')
            require(closed(), 'phone port opened before permission selection')
            if action == 'cancel':
                xdo('key', 'Escape')
                dialog(picker, 'Remote Control')
                require(closed(), 'cancel started phone sharing')
                continue
            if action in ('control', 'left'):
                xdo('key', 'Down')
            xdo('key', 'Return')
            window = dialog(picker, 'Share with phone')

            if action == 'lock':
                # Simulate JWM becoming available and locking this private
                # display. Both the session and Hub must respect that state.
                path = work / 'jwm-ipc.sock'
                with socket.socket(socket.AF_UNIX) as ipc:
                    ipc.settimeout(5)
                    ipc.bind(str(path))
                    ipc.listen(2)
                    for _ in range(2):
                        with ipc.accept()[0] as peer:
                            peer.settimeout(2)
                            with peer.makefile('rb') as reader:
                                require(b'get_system_ui' in reader.readline(512), 'unexpected JWM request')
                            peer.sendall(b'{"success":true,"data":{"active":true,"kind":"lock_screen"}}\n')
                    require(picker.wait(timeout=5) == 0, 'Hub reopened over the lock screen')
                path.unlink()
                wait_for('lock closed the browser port', closed, relay, server)
                picker = start(work / 'resumed-hub.log', 'pick')
                continue

            # Only a public asset is requested on the disposable self-signed
            # endpoint. No PIN or other credential ever goes over this probe.
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            tls.check_hostname = False
            tls.verify_mode = ssl.CERT_NONE
            with closing(http.client.HTTPSConnection(*public, context=tls, timeout=5)) as conn:
                conn.request('GET', '/')
                with conn.getresponse() as response:
                    require(response.status == 200 and b'/phone.js' in response.read(),
                            'missing relayed phone page')
            if action == 'view':
                xdo('windowfocus', '--sync', window, 'key', 'Escape')
            else:
                geometry = xdo('getwindowgeometry', '--shell', window)
                size = dict(line.split('=', 1) for line in geometry.splitlines())
                xdo('mousemove', '--window', window, str(int(size['WIDTH']) - 65),
                    str(int(size['HEIGHT']) - 31), 'click', '1')
            dialog(picker, 'Remote Control')
            wait_for('phone port released', closed, picker, relay, server)
            require(defaults.read_text() == original, 'sharing changed the desktop relay settings')

        # A completed session must not leave stale handlers that swallow
        # normal termination signals in the restored picker.
        picker.terminate()
        require(picker.wait(timeout=8) in (0, -signal.SIGTERM), 'could not terminate the restored Hub')
        cli_log = work / 'cli.log'
        direct = start(cli_log, 'phone', '--gui', '--listen', '127.0.0.1:0')
        window = dialog(direct, 'Share with phone')
        xdo('windowfocus', '--sync', window, 'key', 'Escape')
        require(direct.wait(timeout=8) == 0, 'could not close standalone phone window')
        output = b''.join(path.read_bytes() for path in work.glob('*.log'))
        require(key.read_bytes().strip() not in output and b'PIN:' not in output
                and not re.search(rb'\b\d{4} ?\d{4}\b', output), 'graphical sharing leaked a key or PIN')
        print('Phone Hub Ctrl+P, relay test, consent, defaults, manual route, monitor selection and stop controls passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, nargs='?', default=Path('target/debug/jwm-remote'))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-phone-hub-') as name:
        run(args.binary.resolve(strict=True), Path(name))
