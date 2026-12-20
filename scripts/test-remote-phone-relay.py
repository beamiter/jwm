#!/usr/bin/env python3
"""Test phone HTTPS through a private JWM relay, with no Internet access.

The default test uses two loopback addresses. --netns requires Linux user and
network namespaces, Python 3.12+, iproute2 and util-linux. The desktop and
phone then use disjoint networks with no default routes. Only the relay can
see both networks. Both modes need Xvfb and xdotool.
"""
import argparse
from contextlib import ExitStack, closing, contextmanager, nullcontext
import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import runpy
import socket
import ssl
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
phone = runpy.run_path(str(HERE / 'test-remote-phone.py'))
launch, require, stop, wait_for = (phone[name] for name in ('launch', 'require', 'stop', 'wait_for'))


def separate_networks(cleanup):
    """This process is the phone. Never change interfaces outside the sandbox."""
    require(hasattr(os, 'unshare'), '--netns requires Linux and Python 3.12+')
    uid, gid = os.getuid(), os.getgid()
    original = os.readlink('/proc/self/ns/net')
    os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWNET)
    require(os.readlink('/proc/self/ns/net') != original, 'network isolation failed')
    Path('/proc/self/uid_map').write_text(f'0 {uid} 1\n')
    Path('/proc/self/setgroups').write_text('deny\n')
    Path('/proc/self/gid_map').write_text(f'0 {gid} 1\n')

    def prefix(ns):
        return ['nsenter', '-t', str(ns), '-n', '--'] if ns else []

    def ip(ns, *args):
        return subprocess.check_output([*prefix(ns), 'ip', *args], timeout=5, text=True)

    def namespace():
        child = subprocess.Popen(['unshare', '--net', 'sh', '-ec', 'echo ready; exec cat'],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        cleanup.callback(stop, child)
        require(child.stdout.readline() == b'ready\n', 'network namespace setup failed')
        ip(child.pid, 'link', 'set', 'lo', 'up')
        return child.pid

    ip(None, 'link', 'set', 'lo', 'up')
    desktop, relay = namespace(), namespace()
    for ns, subnet, end in ((desktop, '10.22.0', 'desktop'), (None, '203.0.113', 'phone')):
        other = f'to-{end}'
        ip(None, 'link', 'add', end, 'type', 'veth', 'peer', 'name', other)
        for where, name, suffix in ((ns, end, 2), (relay, other, 1)):
            if where:
                ip(None, 'link', 'set', name, 'netns', str(where))
            ip(where, 'addr', 'add', f'{subnet}.{suffix}/24', 'dev', name)
            ip(where, 'link', 'set', name, 'up')

    for ns, unreachable in ((desktop, '203.0.113.2'), (None, '10.22.0.2')):
        require(not ip(ns, '-4', 'route', 'show', 'default'), 'unexpected default route')
        probe = subprocess.run([*prefix(ns), 'ip', '-4', 'route', 'get', unreachable],
                               capture_output=True, timeout=5)
        require(probe.returncode != 0, 'desktop and phone can reach each other directly')
    return prefix(desktop), prefix(relay), '10.22.0.1', '203.0.113.1'


def run(binary, work, netns):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'XAUTHORITY',
                        'DBUS_SESSION_BUS_ADDRESS', 'SESSION_MANAGER')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), LC_ALL='C', XDG_RUNTIME_DIR=str(work), XDG_SESSION_TYPE='x11',
               XDG_CONFIG_HOME=str(work / 'config'), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'))
    with ExitStack() as cleanup:
        # X11's filesystem socket stays visible across the private networks.
        server, display = launch()
        cleanup.callback(stop, server)
        # Competing hosts need independent screens. On one display X11
        # capture ownership would reject the second host before registration.
        other_server, other_display = launch()
        cleanup.callback(stop, other_server)
        desktop, relay, upstream, public = (separate_networks(cleanup) if netns else
                                            ([], [], '127.0.0.1', '127.0.0.2'))
        key, wrong = work / 'relay.key', work / 'wrong.key'
        for path in (key, wrong):
            subprocess.run([binary, 'keygen', '--output', path], check=True, env=env,
                           stdout=subprocess.DEVNULL, timeout=5)
        desktop_env = env | {'DISPLAY': display}

        def xdo(*args):
            require(server.poll() is None, 'private X server exited')
            return subprocess.check_output([*desktop, 'xdotool', *args], timeout=5,
                                           text=True, env=desktop_env)

        def start(prefix, log, *args, environment=env):
            handle = cleanup.enter_context(log.open('wb'))
            child = subprocess.Popen([*prefix, binary, *args], env=environment, stderr=handle,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
            cleanup.callback(stop, child)
            return child

        log = work / 'relay'
        service = start(relay, log, 'relay', '--listen', f'{upstream}:0', '--relay-key-file', key,
                        '--phone-id', 'home', '--phone-listen', f'{public}:0')
        endpoint = wait_for('relay startup', lambda: re.search(
            rf'relay listening on ({re.escape(upstream)}:\d+)', log.read_text()), service)[1]

        def route(label='home', access=key):
            return ['--relay', f'{label}@{endpoint}', '--relay-key-file', access]

        def reject(reason, **kwargs):
            process = subprocess.run([*desktop, binary, 'phone', *route(**kwargs), '--public-host', public],
                                     timeout=15, capture_output=True, env=env | {'DISPLAY': other_display})
            require(process.returncode == 1 and reason in process.stderr and b'PIN:' not in process.stderr,
                    f'expected rejection before pairing ({reason.decode()})')

        reject(b'relay authentication failed', access=wrong)
        reject(b'--phone-id', label='other')
        for mode in ('view-only', 'control', 'outage'):
            control = mode != 'view-only'
            xdo('mousemove', '10', '20')
            before = xdo('getmouselocation', '--shell')
            host_log = work / f'host-{mode}'
            host = start(desktop, host_log, 'phone', *route(), '--public-host', public,
                         *(['--allow-input'] if control else []), environment=desktop_env)

            def announcement(pattern):
                return wait_for('relayed phone startup', lambda: re.search(
                    pattern, host_log.read_text(errors='replace')), host, service, server)[1]

            pin = announcement(r'PIN: (\d{8})')
            port = int(announcement(rf'https://{re.escape(public)}:(\d+)/'))
            fingerprint = announcement(r'Certificate SHA-256: ([0-9a-f]{64})')
            reject(b'another desktop is already using')
            doctor = subprocess.run([*desktop, binary, 'doctor', *route()], env=desktop_env,
                                    timeout=15, capture_output=True, text=True)
            require(doctor.returncode == 0 and 'ID home: no host registered' in doctor.stdout,
                    'phone session interfered with the desktop relay ID')

            origin = f'https://{public}:{port}'
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            # The desktop creates a temporary certificate. Check it against the
            # desktop announcement on every connection before sending any data.
            tls.check_hostname = False
            tls.verify_mode = ssl.CERT_NONE

            @contextmanager
            def connection():
                with closing(http.client.HTTPSConnection(public, port, timeout=10, context=tls)) as conn:
                    conn.connect()
                    conn.auto_open = False
                    certificate = conn.sock.getpeercert(binary_form=True)
                    require(hashlib.sha256(certificate).hexdigest() == fingerprint,
                            'relay did not present the desktop certificate')
                    yield conn

            def request(path, status, data=None, *, token=None, source=origin, reuse=None, frame_id=None):
                headers = {'Origin': source, 'Content-Type': 'application/json'}
                if frame_id is not None:
                    headers['X-JWM-Frame'] = str(frame_id)
                if token:
                    headers['Authorization'] = f'Bearer {token}'
                body = json.dumps(data).encode() if data is not None else None
                try:
                    with (nullcontext(reuse) if reuse else connection()) as conn:
                        conn.request('GET' if path == '/' else 'POST', path, body, headers)
                        with conn.getresponse() as response:
                            require(response.status == status, f'{path}: expected {status}, got {response.status}')
                            if path == '/frame' and status == 200:
                                require(response.getheader('X-JWM-Frame') == '1', 'unexpected static image revision')
                            return response.read()
                except Exception as error:
                    # Only release type/known categorical signatures to CI,
                    # not process logs, room parameters, endpoint, PIN or tokens.
                    fixed_signatures = (
                        'Phone sharing ended.', 'phone listener stopped',
                        'Connection refused', 'Connection reset',
                        'relay authentication failed', 'another desktop is already using',
                        'Broken pipe', 'Control Center', 'idle timeout', 'timed out',
                        'failed to read', 'failed to connect', 'GLX', 'display unavailable',
                    )
                    def buckets(file):
                        text = file.read_text(errors='replace')
                        return [tag for tag in fixed_signatures if tag.casefold() in text.casefold()]
                    receipt = dict(mode=mode, path=path, expected=status,
                                   phase=type(error).__name__, reused=reuse is not None,
                                   host_poll=host.poll(), relay_poll=service.poll(),
                                   x11_poll=server.poll(), host_flags=buckets(host_log),
                                   relay_flags=buckets(log))
                    receipt["at_us"] = time.time_ns() // 1000
                    print('PHONE_RELAY_FAILURE_RECEIPT', json.dumps(receipt), flush=True)
                    if os.environ.get("JWM_DIAG_PHONE_SLOT"):
                        # Read only output that matches the bounded, static
                        # diagnostic grammar, never credentials or log text.
                        time.sleep(.08)
                        grammar = r"PHONE_SLOT_TRACE at=\d+ stage=(?:listener_drop|slot_claim|listener_open|forward_begin|forward_end) leases=\d+"
                        rows = [line for line in log.read_text(errors='replace').splitlines()
                                if re.fullmatch(grammar,line)]
                        for row in rows[-40:]:
                            print(row, flush=True)
                    raise

            require(b'/phone.js' in request('/', 200), 'phone page missing')
            request('/frame', 401)
            request('/pair', 403, {'pin': pin}, source=f'https://{upstream}:{port}')
            # The desktop must authorize every request on a persistent TLS
            # stream. The final request has no token and must be rejected.
            with connection() as conn:
                grant = json.loads(request('/pair', 200, {'pin': pin}, reuse=conn))
                token = grant['token']
                require(token and grant['allow_input'] is control, 'unexpected input grant')
                require(grant['relayed'] is True and grant['session_seconds'] == 1800
                        and grant['idle_seconds'] == 90, 'incorrect relay connection details')
                image = request('/frame', 200, token=token, reuse=conn, frame_id=0)
                require(image.startswith(b'\xff\xd8\xff') and image.endswith(b'\xff\xd9'), 'missing desktop JPEG')
                # Poll beyond the capture interval. Confirmed pixels are free,
                # but requesting recovery must not wait for a desktop change.
                time.sleep(.11)
                request('/frame', 204, token=token, reuse=conn, frame_id=1)
                time.sleep(.11)
                recovered = request('/frame', 200, token=token, reuse=conn, frame_id=0)
                require(image == recovered, 'unchanged JPEG unavailable after a lost response')
                # An idle pair of keep-alive streams must leave room for a
                # new browser. The third response closes its stream promptly.
                with connection() as second, connection() as third:
                    request('/frame', 204, token=token, reuse=second, frame_id=1)
                    request('/frame', 204, token=token, reuse=third, frame_id=1)
                    require(second.sock is not None and third.sock is None, 'relay worker starvation')
                request('/frame', 401, reuse=conn, frame_id=1)
                if mode == 'outage':
                    # Kill the private relay while a paired browser is connected.
                    # The desktop must revoke this grant, even if the browser
                    # never gets a chance to send /disconnect.
                    service.kill()
                    service.wait(timeout=5)
                    require(host.wait(timeout=10) == 1, 'relay loss did not stop sharing with an error')
                    print('Relay loss ended an active phone session')
                    continue
            tap = {'type': 'tap', 'x': .25, 'y': .75}
            request('/input', 401, tap, token=token + 'x')
            require(xdo('getmouselocation', '--shell') == before, 'invalid token moved the pointer')
            request('/input', 204 if control else 403, tap, token=token)
            if control:
                width, height = map(int, xdo('getdisplaygeometry').split())

                def moved():
                    pos = dict(line.split('=') for line in xdo('getmouselocation', '--shell').splitlines())
                    return abs(int(pos['X']) - width / 4) <= 1 and abs(int(pos['Y']) - height * .75) <= 1

                wait_for('relayed XTEST tap', moved, host, service, server)
            else:
                require(xdo('getmouselocation', '--shell') == before, 'view-only input reached the desktop')
            request('/disconnect', 204, token=token)
            require(host.wait(timeout=10) == 0, 'desktop did not stop after disconnect')
            require(service.poll() is None, 'relay exited with the phone session')

            def port_released():
                with socket.socket() as probe:
                    probe.settimeout(1)
                    return probe.connect_ex((public, port)) == errno.ECONNREFUSED

            wait_for('public listener closed after disconnect', port_released, service)
            require(pin not in log.read_text() and token not in log.read_text(),
                    'phone secret was logged by the relay')
            print('Relayed HTTPS, pairing and X11 passed', mode)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, nargs='?', default=Path('target/debug/jwm-remote'))
    parser.add_argument('--netns', action='store_true', help='run across two isolated networks')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-phone-relay-') as root:
        run(args.binary.resolve(strict=True), Path(root), args.netns)
