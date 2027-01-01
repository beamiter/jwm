#!/usr/bin/env python3
"""Exercise the phone HTTPS API and XTEST on owned Xvfb displays.

Requires Xvfb, xdotool, xmodmap and x11-utils (xdpyinfo, xev, xmessage). Pass the path to
a built jwm-remote. No ambient desktop, phone, browser or CA is needed.
"""
import argparse
from contextlib import closing, ExitStack
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import runpy
import ssl
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
launch = runpy.run_path(str(HERE / 'test-remote-viewer-e2e.py'))['launch']
helpers = runpy.run_path(str(HERE / 'test-remote-managed-clipboard.py'))
stop, wait_for, require = (helpers[name] for name in ('stop', 'wait_for', 'require'))


def run(binary, work, control):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'XAUTHORITY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET',
                        'DBUS_SESSION_BUS_ADDRESS', 'SESSION_MANAGER')
           and not k.startswith('JWM_REMOTE_')}
    with ExitStack() as cleanup:
        # Force fresh readbacks of unchanged pixels in the view-only case.
        server, display = launch(disable_damage=not control)
        cleanup.callback(stop, server)
        env.update(DISPLAY=display, LC_ALL='C', HOME=str(work), XDG_RUNTIME_DIR=str(work),
                   XDG_CONFIG_HOME=str(work / 'config'), XDG_STATE_HOME=str(work / 'state'),
                   XDG_CACHE_HOME=str(work / 'cache'), XDG_SESSION_TYPE='x11')
        if not control:
            extensions = subprocess.check_output(['xdpyinfo', '-queryExtensions'], env=env, timeout=5)
            require(b'DAMAGE' not in extensions, 'Xvfb did not disable DAMAGE')

        def start(*args, stdout=subprocess.DEVNULL, stderr=None):
            proc = subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr)
            cleanup.callback(stop, proc)
            return proc

        def xdo(*args):
            require(server.poll() is None, 'owned X server exited')
            return subprocess.check_output(['xdotool', *args], env=env, timeout=5, text=True)

        events = work / 'xev'
        observer = start('xev', '-root', '-event', 'keyboard', '-event', 'mouse', '-1',
                         stdout=cleanup.enter_context(events.open('wb')))

        def ready():
            xdo('mousemove', '15', '30', 'mousemove', '30', '45')
            return b'MotionNotify' in events.read_bytes()

        wait_for('owned X input observer', ready, observer, server)
        baseline = xdo('getmouselocation', '--shell')
        log = work / 'host'
        host = start(binary, 'phone', '--listen', '127.0.0.1:0', *(['--allow-input'] if control else []),
                     stderr=cleanup.enter_context(log.open('wb')))

        def announcement(pattern):
            return wait_for('phone host startup', lambda: re.search(pattern, log.read_text(errors='replace')),
                            host, server)[1]

        port = int(announcement(r'https://127\.0\.0\.1:(\d+)/'))
        fingerprint = announcement(r'Certificate SHA-256: ([0-9a-f]{64})')
        pin = announcement(r'PIN: ([0-9]{8})')
        origin = f'https://127.0.0.1:{port}'
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        # This host creates a fresh self-signed certificate. Pin it to the
        # local child announcement on every connection before sending data.
        tls.check_hostname = False
        tls.verify_mode = ssl.CERT_NONE

        def request(path, expected, data=None, *, token=None, source=origin, method='POST',
                    frame_id=None, save_data=False, reading=False):
            headers = {'Origin': source, 'Content-Type': 'application/json'}
            if frame_id is not None:
                headers['X-JWM-Frame'] = str(frame_id)
            if save_data:
                headers['X-JWM-Data-Saver'] = '1'
            if reading:
                headers['X-JWM-Reading'] = '1'
            if token is not None:
                headers['Authorization'] = f'Bearer {token}'
            body = json.dumps(data).encode() if data is not None else None
            with closing(http.client.HTTPSConnection('127.0.0.1', port, context=tls, timeout=10)) as client:
                client.connect()
                client.auto_open = False
                cert = client.sock.getpeercert(binary_form=True)
                require(hashlib.sha256(cert).hexdigest() == fingerprint, 'unexpected TLS certificate')
                client.request(method, path, body, headers)
                with client.getresponse() as reply:
                    statuses = expected if isinstance(expected, tuple) else (expected,)
                    require(reply.status in statuses, f'{path} returned {reply.status}, expected {expected}')
                    require(reply.getheader('Cache-Control') == 'no-store', f'{path} may cache private data')
                    payload = reply.read()
                    if reply.status == 204:
                        require(not payload, f'{path} sent a body with 204')
                    if path == '/frame' and reply.status == 200:
                        require(reply.headers.get_content_type() == 'image/jpeg'
                                and payload.startswith(b'\xff\xd8\xff') and payload.endswith(b'\xff\xd9'),
                                'missing JPEG desktop frame')
                        return payload, reply.getheader('X-JWM-Frame')
                    return payload

        for path in ('/', '/phone.js', '/phone.css'):
            page = request(path, 200, method='GET')
            require(page and pin.encode() not in page, f'empty asset or pairing PIN leaked in {path}')

        tap = {'type': 'tap', 'x': .25, 'y': .75}
        request('/frame', 401)
        request('/input', 401, tap)
        request('/pair', 403, {'pin': pin}, source='https://example.invalid')
        request('/pair', 401, {'pin': f'{(int(pin) + 1) % 100000000:08d}'})
        session = json.loads(request('/pair', 200, {'pin': pin}))
        token = session['token']
        require(session['text_limit'] == 128, 'wrong single-run text limit')
        require(session['unicode_input'] is control, 'wrong Unicode input capability')
        require(session['horizontal_scroll'] is control, 'wrong horizontal scroll capability')
        require(session['cursorless_reading'] is True, 'X11 did not offer cursor-free reading')
        require(session.get('layout') is None, 'single screen produced a monitor selector')
        require(session.get('jwm_shortcuts') is None, 'standalone X11 advertised native JWM commands')
        require(isinstance(token, str) and token and session['allow_input'] is control, 'wrong session grant')
        require(session['relayed'] is False and session['session_seconds'] == 1800
                and session['idle_seconds'] == 90, 'incorrect direct connection details')
        request('/pair', 409, {'pin': pin})
        request('/frame', 401, token=token + 'x')
        request('/disconnect', 401)

        def frame(confirmed=None, save_data=False, reading=False):
            return request('/frame', (200, 204), token=token, frame_id=confirmed,
                           save_data=save_data, reading=reading)

        initial, revision = wait_for('first JPEG', frame, host, server)
        require(revision == '1', 'missing initial JPEG revision')
        request('/input', 422 if control else 403, {'type': 'jwm', 'action': 'app_launcher'}, token=token)
        request('/input', 403, tap, token=token, source='https://example.invalid')
        if not control:
            request('/input', 403, tap, token=token)
            request('/input', 403, tap | {'type': 'scroll', 'dx': 1}, token=token)
            request('/input', 403, {'type': 'key', 'key': 'Ctrl+V'}, token=token)
            request('/input', 403, {'type': 'text', 'text': 'Hello'}, token=token)
            request('/input', 403, {'type': 'text', 'text': '手机中文'}, token=token)
            require(b'KeyPress' not in events.read_bytes(), 'view-only shortcut reached X11')
        require(xdo('getmouselocation', '--shell') == baseline and b'ButtonPress' not in events.read_bytes(),
                'a rejected request moved or clicked the pointer')

        if not control:
            # Poll beyond the capture rate limit. A confirmed image costs no
            # body, but a browser that lost its image can recover immediately.
            time.sleep(.11)
            request('/frame', 204, token=token, frame_id=revision)
            time.sleep(.11)
            require(frame(0) == (initial, revision), 'lost static JPEG was not restored')
            time.sleep(.11)
            request('/frame', 204, token=token, frame_id=revision, save_data=True)
            # The cursor stays still. Mapping a window in the private desktop
            # must produce a different image even without a remote input.
            window = start('xmessage', '-bg', 'orange', '-geometry', '300x120+20+20', 'JWM phone test')
            changed, next_revision = wait_for('changed desktop JPEG', lambda: frame(revision, True),
                                              window, host, server)
            require(changed != initial and next_revision == '2', 'new desktop did not advance the JPEG revision')
            restored, normal_revision = wait_for('restored normal JPEG', lambda: frame(next_revision),
                                                  window, host, server)
            require(len(restored) > len(changed) and normal_revision == '3',
                    'leaving data saver did not restore original quality')
            time.sleep(.11)
            request('/frame', 204, token=token, frame_id=normal_revision)
            # Reading suppresses only the composited sprite. On a static
            # desktop both transitions must still produce a fresh frame.
            stationary = xdo('getmouselocation', '--shell')
            clean, clean_id = wait_for('cursor-free reading', lambda: frame(normal_revision, reading=True),
                                       window, host, server)
            require(clean != restored, 'reading kept the cursor')
            visible, _ = wait_for('cursor restored', lambda: frame(clean_id), window, host, server)
            require(visible == restored, 'leaving reading did not restore the pointer')
            require(xdo('getmouselocation', '--shell') == stationary, 'reading moved the desktop pointer')
        else:
            def send(action, **fields):
                request('/input', 204, {'type': action, **fields}, token=token)

            def observed(pattern):
                return re.search(pattern, events.read_bytes())

            def releases():
                return len(re.findall(rb'ButtonRelease .*button 1,', events.read_bytes()))

            request('/input', 400, {'type': 'tap', 'x': .5}, token=token)
            request('/input', 422, tap | {'x': 1.01}, token=token)
            request('/input', 422, tap | {'type': 'scroll', 'dy': 6}, token=token)
            request('/input', 422, tap | {'type': 'scroll', 'dx': -6}, token=token)
            request('/input', 422, tap | {'type': 'scroll', 'dx': 1, 'dy': 1}, token=token)
            for key in ('Control_L', 'Ctrl+X', 'Ctrl+Shift+X', 'Ctrl+Shift', 'Ctrl+Shift+v',
                        'Shift_L', 'Shift+Delete', 'Shift+Ctrl+C'):
                request('/input', 422, {'type': 'key', 'key': key}, token=token)
            for text in ('', 'bad\n', 'bad\t', 'a中\n', '中文\u202e', '中文\u2028', 'a' * 129, '中' * 129):
                request('/input', 422, {'type': 'text', 'text': text}, token=token)
            require(not observed(rb'KeyPress'), 'invalid shortcut reached X11')
            xdo('keydown', 'Shift_L')
            try:
                request('/input', 422, {'type': 'key', 'key': 'Ctrl+C'}, token=token)
                request('/input', 422, {'type': 'key', 'key': 'Ctrl+Space'}, token=token)
                request('/input', 422, {'type': 'key', 'key': 'Ctrl+Shift+C'}, token=token)
                request('/input', 422, {'type': 'key', 'key': 'Shift'}, token=token)
                request('/input', 422, {'type': 'key', 'key': 'Enter'}, token=token)
                request('/input', 422, {'type': 'text', 'text': 'b'}, token=token)
                request('/input', 422, {'type': 'text', 'text': '你好'}, token=token)
            finally:
                xdo('keyup', 'Shift_L')
            send('text', text='J w!')
            wait_for('short text delivery', lambda: observed(rb'KeyRelease .* exclam\)'),
                     observer, host, server)
            typed = re.findall(rb'KeyPress .*keycode [0-9]+ \(keysym [^,]+, ([^)]+)\)', events.read_bytes())
            require([k for k in typed if not k.startswith(b'Shift_')] == [b'J', b'space', b'w', b'exclam'],
                    'text reordered or rejected prefix reached X11')
            xdo('key', 'Caps_Lock')
            try:
                send('text', text='aA' * 64)
                wait_for('full text under Caps Lock', lambda: len(re.findall(
                    rb'KeyRelease .* [Aa]\)', events.read_bytes())) == 128, observer, host, server)
                letters = re.findall(rb'KeyPress .* ([Aa])\)', events.read_bytes())
                require(b''.join(letters) == b'aA' * 64, 'Caps Lock changed typed text')
            finally:
                xdo('key', 'Caps_Lock')
            require(xdo('getmouselocation', '--shell') == baseline, 'invalid input reached X11')
            # Selection on the phone must work without a desktop IME and
            # leave the original keyboard, including empty slots, intact.
            def mapping():
                return subprocess.check_output(['xmodmap', '-pke'], env=env, timeout=5)

            old = mapping()
            send('text', text='中文，𠮷！')
            wait_for('committed Chinese text', lambda: observed(rb'KeyRelease .*keysym 0x100ff01,'),
                     observer, host, server)
            symbols = re.findall(rb'KeyPress .*keysym 0x(1[0-9a-f]{6}),', events.read_bytes())
            require([int(s, 16) & 0xffffff for s in symbols] == list(map(ord, '中文，𠮷！')),
                    'Unicode text was lost, repeated or out of order')
            require(mapping() == old, 'temporary Unicode bindings survived text input')
            request('/input', 204, tap, token=token)
            width, height = map(int, xdo('getdisplaygeometry').split())
            position = dict(line.split('=') for line in xdo('getmouselocation', '--shell').splitlines())
            require(abs(int(position['X']) - width * tap['x']) <= 1
                    and abs(int(position['Y']) - height * tap['y']) <= 1, 'wrong tap coordinates')
            send('right', x=.5, y=.5)
            send('scroll', x=.5, y=.5, dy=1)
            send('scroll', x=.5, y=.5, dy=-1)
            send('scroll', x=.5, y=.5, dx=2)
            send('scroll', x=.5, y=.5, dx=-2)
            for key in ('Ctrl+A', 'Ctrl+C', 'Ctrl+V', 'Ctrl+Z', 'Ctrl+F',
                        'Ctrl+Space', 'Ctrl+S', 'Ctrl+ArrowLeft', 'Ctrl+ArrowRight', 'Ctrl+Backspace',
                        'Ctrl+L', 'Ctrl+R', 'Ctrl+E', 'Ctrl+U', 'Ctrl+Shift+C', 'Ctrl+Shift+V',
                        'Shift', 'Shift+Tab', 'Shift+Enter', 'Shift+Home', 'Shift+End', 'Shift+Space',
                        'Shift+ArrowLeft', 'Shift+ArrowRight', 'Shift+ArrowUp', 'Shift+ArrowDown',
                        'Home', 'End', 'PageUp', 'PageDown', 'Delete', 'Enter', 'A', 'a'):
                send('key', key=key)
            send('down', x=.1, y=.1)
            send('move', x=.9, y=.9)
            wait_for('drag with left button held', lambda: observed(rb'MotionNotify .*state 0x100,'),
                     observer, host, server)
            for button in (b'1', b'3', b'4', b'5', b'6', b'7'):
                for event in (b'ButtonPress', b'ButtonRelease'):
                    require(observed(event + rb' .*button ' + button + rb','), 'missing pointer event')
            for key in (b'A', b'a'):
                require(observed(rb'KeyPress .* ' + key + rb'\)'), 'wrong Shift state for ASCII input')
            for event in (b'KeyPress', b'KeyRelease'):
                require(observed(event + rb' .* Return\)'), 'missing Enter event')
                for sym in b'a c v z f s space Left Right BackSpace l r e u'.split():
                    require(observed(event + rb' .*state 0x4, .* ' + sym + rb'\)'),
                            'shortcut missing Control state')
                for sym in (b'C', b'V'):
                    require(observed(event + rb' .*state 0x5, .* ' + sym + rb'\)'),
                            'terminal shortcut missing Control or Shift')
                for sym in b'ISO_Left_Tab Return Home End space Left Right Up Down'.split():
                    require(observed(event + rb' .*state 0x1, .* ' + sym + rb'\)'),
                            'missing Shift chord for ' + sym.decode())
                require(len(re.findall(event + rb' .* Control_[LR]\)', events.read_bytes())) == 16,
                        'Control press/release count mismatch')
                for name in (b'Home', b'End', b'Prior', b'Next', b'Delete'):
                    require(observed(event + rb' .*state 0x0, .* ' + name + rb'\)'),
                            'missing navigation key or stuck modifier')

            # Simulate losing the phone mid-drag without sending release or
            # another input. The host must end the gesture on its own timer.
            require(releases() == 1, 'drag released before lease expiry')
            wait_for('expired drag lease', lambda: releases() == 2, observer, host, server, timeout=6)
            send('double', x=.4, y=.4)
            wait_for('double click released twice', lambda: releases() == 4, observer, host, server)
            send('down', x=.4, y=.4)
            wait_for('fresh drag after lease expiry',
                     lambda: len(re.findall(rb'ButtonPress .*button 1,', events.read_bytes())) == 5,
                     observer, host, server)
            require(releases() == 4, 'fresh drag was not held')

        request('/disconnect', 204, token=token)
        require(host.wait(timeout=8) == 0, 'phone host did not stop cleanly')
        if control:
            wait_for('held button released on disconnect', lambda: releases() == 5, observer, server)
        require(token not in log.read_text(errors='replace'), 'session token printed by host')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, nargs='?', default=Path('target/debug/jwm-remote'))
    args = parser.parse_args()
    for control in (False, True):
        with tempfile.TemporaryDirectory(prefix='jwm-phone-') as directory:
            run(args.binary.resolve(strict=True), Path(directory), control)
        print('Phone HTTPS and X11 passed', 'control' if control else 'view-only')
