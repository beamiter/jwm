#!/usr/bin/env python3
"""Exercise the phone HTTPS API and XTEST on owned Xvfb displays.

Requires Xvfb, xdotool and x11-utils (xdpyinfo, xev, xmessage). Pass the path to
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

        def request(path, expected, data=None, *, token=None, source=origin, method='POST', frame_id=None):
            headers = {'Origin': source, 'Content-Type': 'application/json'}
            if frame_id is not None:
                headers['X-JWM-Frame'] = str(frame_id)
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
        require(isinstance(token, str) and token and session['allow_input'] is control, 'wrong session grant')
        require(session['relayed'] is False and session['session_seconds'] == 1800
                and session['idle_seconds'] == 90, 'incorrect direct connection details')
        request('/pair', 409, {'pin': pin})
        request('/frame', 401, token=token + 'x')
        request('/disconnect', 401)

        def frame(confirmed=None):
            return request('/frame', (200, 204), token=token, frame_id=confirmed)

        initial, revision = wait_for('first JPEG', frame, host, server)
        require(revision == '1', 'missing initial JPEG revision')
        # Host CPU only. Use the task-group counters from procfs, including
        # completed request threads. The host, Xvfb and HOME belong to the fixture.
        def host_cpu_ticks():
            data = Path(f'/proc/{host.pid}/stat').read_text()
            fields = data[data.rindex(')') + 2:].split()
            return int(fields[11]) + int(fields[12])

        require(not control, 'CPU probe is view-only')
        sample_count = 48
        started = host_cpu_ticks()
        public_latencies = []
        for _ in range(sample_count):
            # More than the server's 75ms capture rate limit, plus margin.
            # DAMAGE was disabled on the owned display, so the host must
            # check fresh pixels rather than reuse a compositor damage event.
            time.sleep(.11)
            before = time.perf_counter_ns()
            request('/frame', 204, token=token, frame_id=revision)
            public_latencies.append(time.perf_counter_ns() - before)
        static_cpu = host_cpu_ticks() - started
        request('/input', 403, tap, token=token, source='https://example.invalid')
        if not control:
            request('/input', 403, tap, token=token)
        require(xdo('getmouselocation', '--shell') == baseline and b'ButtonPress' not in events.read_bytes(),
                'a rejected request moved or clicked the pointer')

        if not control:
            # Poll beyond the capture rate limit. A confirmed image costs no
            # body, but a browser that lost its image can recover immediately.
            time.sleep(.11)
            request('/frame', 204, token=token, frame_id=revision)
            time.sleep(.11)
            require(frame(0) == (initial, revision), 'lost static JPEG was not restored')
            # The cursor stays still. Mapping a window in the private desktop
            # must produce a different image even without a remote input.
            window = start('xmessage', '-bg', 'orange', '-geometry', '300x120+20+20', 'JWM phone test')
            changed, next_revision = wait_for('changed desktop JPEG', lambda: frame(revision), window, host, server)
            require(changed != initial and next_revision == '2', 'new desktop did not advance the JPEG revision')
            print(json.dumps(dict(stage='static-host-cpu', unchanged_requests=sample_count,
                                  cpu_ticks=static_cpu, ticks_per_second=os.sysconf('SC_CLK_TCK'),
                                  static_sha=hashlib.sha256(initial).hexdigest(),
                                  changed_sha=hashlib.sha256(changed).hexdigest(),
                                  geometry=xdo('getdisplaygeometry').strip(),
                                  client_wall_ns=public_latencies)), flush=True)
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
            require(xdo('getmouselocation', '--shell') == baseline, 'invalid input reached X11')
            request('/input', 204, tap, token=token)
            width, height = map(int, xdo('getdisplaygeometry').split())
            position = dict(line.split('=') for line in xdo('getmouselocation', '--shell').splitlines())
            require(abs(int(position['X']) - width * tap['x']) <= 1
                    and abs(int(position['Y']) - height * tap['y']) <= 1, 'wrong tap coordinates')
            send('right', x=.5, y=.5)
            send('scroll', x=.5, y=.5, dy=1)
            for key in ('Enter', 'A', 'a'):
                send('key', key=key)
            send('down', x=.1, y=.1)
            send('move', x=.9, y=.9)
            wait_for('drag with left button held', lambda: observed(rb'MotionNotify .*state 0x100,'),
                     observer, host, server)
            for button in (b'1', b'3', b'5'):
                for event in (b'ButtonPress', b'ButtonRelease'):
                    require(observed(event + rb' .*button ' + button + rb','), 'missing pointer event')
            for key in (b'A', b'a'):
                require(observed(rb'KeyPress .* ' + key + rb'\)'), 'wrong Shift state for ASCII input')
            for event in (b'KeyPress', b'KeyRelease'):
                require(observed(event + rb' .* Return\)'), 'missing Enter event')

            # Simulate losing the phone mid-drag without sending release or
            # another input. The host must end the gesture on its own timer.
            require(releases() == 1, 'drag released before lease expiry')
            wait_for('expired drag lease', lambda: releases() == 2, observer, host, server, timeout=6)
            send('down', x=.4, y=.4)
            wait_for('fresh drag after lease expiry',
                     lambda: len(re.findall(rb'ButtonPress .*button 1,', events.read_bytes())) == 3,
                     observer, host, server)
            require(releases() == 2, 'fresh drag was not held')

        request('/disconnect', 204, token=token)
        require(host.wait(timeout=8) == 0, 'phone host did not stop cleanly')
        if control:
            wait_for('held button released on disconnect', lambda: releases() == 3, observer, server)
        require(token not in log.read_text(errors='replace'), 'session token printed by host')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, nargs='?', default=Path('target/debug/jwm-remote'))
    args = parser.parse_args()
    for control in (False,):
        with tempfile.TemporaryDirectory(prefix='jwm-phone-') as directory:
            run(args.binary.resolve(strict=True), Path(directory), control)
        print('Phone HTTPS and X11 passed', 'control' if control else 'view-only')
