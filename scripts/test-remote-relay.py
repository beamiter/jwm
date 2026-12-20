#!/usr/bin/env python3
"""Exercise the headless relay, desktop authentication and input on two owned Xvfb servers."""
import argparse
import ipaddress
import json
import os
import re
import runpy
import secrets
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import ExitStack
from pathlib import Path

HERE = Path(__file__).resolve().parent
launch = runpy.run_path(str(HERE / 'test-remote-viewer-e2e.py'))['launch']
helpers = runpy.run_path(str(HERE / 'test-remote-managed-clipboard.py'))
stop, wait_for, records, require = (helpers[name] for name in ('stop', 'wait_for', 'records', 'require'))


def isolated_networks(cleanup):
    """Two homes with overlapping addresses. No connection to the real network."""
    for tool in ('ip', 'nft', 'tc', 'unshare', 'nsenter', 'sysctl'):
        require(shutil.which(tool), f'--nat needs {tool}')
    require(hasattr(os, 'unshare'), '--nat needs Linux and Python 3.12+')
    uid, gid = os.getuid(), os.getgid()
    original = os.readlink('/proc/self/ns/net')
    # Enter the outer namespace before changing any interface or route.
    # Root here maps only to the caller. All networks disappear on exit.
    os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWNET)
    require(original != os.readlink('/proc/self/ns/net'), 'network isolation failed')
    Path('/proc/self/uid_map').write_text(f'0 {uid} 1\n')
    Path('/proc/self/setgroups').write_text('deny\n')
    Path('/proc/self/gid_map').write_text(f'0 {gid} 1\n')

    def prefix(ns):
        return ['nsenter', '-t', str(ns), '-n', '--'] if ns else []

    def execute(ns, *command, rules=None):
        return subprocess.run([*prefix(ns), *command], check=True, text=True, timeout=8,
                              input=rules, stdout=subprocess.PIPE).stdout

    def namespace():
        child = subprocess.Popen(['unshare', '--net', 'sh', '-ec', 'echo ready; exec cat'],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        cleanup.callback(stop, child)
        require(child.stdout.readline() == b'ready\n', 'network namespace setup failed')
        execute(child.pid, 'ip', 'link', 'set', 'lo', 'up')
        return child.pid

    def link(left, right):
        execute(None, 'ip', 'link', 'add', left[1], 'type', 'veth', 'peer', 'name', right[1])
        for ns, name, addr in (left, right):
            if ns:
                execute(None, 'ip', 'link', 'set', name, 'netns', str(ns))
            execute(ns, 'ip', 'address', 'add', addr, 'dev', name)
            execute(ns, 'ip', 'link', 'set', name, 'up')

    server = '192.0.2.100'
    execute(None, 'ip', 'link', 'set', 'lo', 'up')
    execute(None, 'ip', 'address', 'add', server + '/32', 'dev', 'lo')
    routers, desktops = [], []
    for index, subnet in enumerate(('198.51.100', '203.0.113')):
        router, desktop = namespace(), namespace()
        routers.append(router)
        desktops.append(prefix(desktop))
        uplink, wan, lan = f'uplink{index}', f'wan{index}', f'lan{index}'
        link((None, uplink, f'{subnet}.1/24'), (router, wan, f'{subnet}.2/24'))
        link((router, lan, '10.22.0.1/24'), (desktop, f'desk{index}', '10.22.0.2/24'))
        execute(router, 'ip', 'route', 'add', server + '/32', 'via', f'{subnet}.1')
        execute(desktop, 'ip', 'route', 'add', 'default', 'via', '10.22.0.1')
        execute(router, 'sysctl', '-qw', 'net.ipv4.ip_forward=1')
        execute(router, 'nft', '-f', '-', rules=f"""
table ip nat {{
    chain postrouting {{
        type nat hook postrouting priority srcnat; policy accept;
        oifname "{wan}" counter masquerade
    }}
}}
table ip filter {{
    chain forward {{
        type filter hook forward priority filter; policy drop;
        ct state established,related accept
        iifname "{lan}" ip daddr {server} tcp dport 1-65535 accept
    }}
}}
""")
    def set_delay(ms):
        # Each desktop-to-desktop round trip traverses four delayed links.
        for index, router in enumerate(routers):
            for ns, name in ((router, f'wan{index}'), (None, f'uplink{index}')):
                execute(ns, 'tc', 'qdisc', 'replace', 'dev', name, 'root', 'netem', 'delay', f'{ms}ms')

    set_delay(20)

    def check_traffic():
        for router in routers:
            rules = execute(router, 'nft', 'list', 'chain', 'ip', 'nat', 'postrouting')
            require(re.search(r'counter packets [1-9]', rules), 'a desktop bypassed its NAT')

    host, viewer = desktops
    prefixes = {'host': host, 'connect': viewer, 'session': viewer, 'pick': viewer}
    return server, prefixes, check_traffic, set_delay


def relay_peer(child):
    """Read the live TCP peer of just this test process, including on dual-stack hosts."""
    import psutil
    process = psutil.Process(child.pid)
    connections = process.net_connections if hasattr(process, 'net_connections') else process.connections
    sockets = connections(kind='tcp')
    require(not any(s.status == psutil.CONN_LISTEN for s in sockets), 'unexpected TCP listener')
    peers = {s.raddr for s in sockets if s.status == psutil.CONN_ESTABLISHED}
    require(len(peers) == 1, 'expected a single established relay endpoint')
    peer, = peers
    address = ipaddress.ip_address(peer.ip)
    return getattr(address, 'ipv4_mapped', None) or address, peer.port


def check_existing_relay(binary, source, display, route, start, command, log, require_public):
    """Use only a fresh test ID. Never restart, probe or reconfigure a shared relay."""
    from Xlib import X
    from Xlib import display as xdisplay

    with ExitStack() as cleanup:
        origin = xdisplay.Display(source)
        cleanup.callback(origin.close)
        screen = xdisplay.Display(display)
        cleanup.callback(screen.close)
        root = origin.screen().root
        host = start('host', 'host', '--display', source, '--capture-source', 'root',
                     '--allow-input', '--fixed-jpeg-quality', *route)

        def registrations():
            return log('host').count('registered at relay')

        def paint(color):
            root.change_attributes(background_pixel=color)
            root.clear_area()
            origin.sync()

        def exercise(mode):
            paint(0x2468bc)
            args = ['connect', '--toggle', f'--{mode}', '--display', display,
                    '--window-size', '640x400', '--jpeg', *route]
            before = time.monotonic()
            viewer = start(mode, *args)
            wait_for('desktop connection', lambda: 'connected; ' in log(mode), host, viewer, timeout=25)
            label = 'view-only' if mode == 'view-only' else 'keyboard + pointer'
            require(f'connected; {label}; clipboard off' in log(mode), 'unexpected session permissions')
            peer, port = relay_peer(host)
            require(relay_peer(viewer) == (peer, port), 'desktops reached different relay endpoints')
            public = peer.is_global and not peer.is_multicast and not peer.is_reserved
            require(public or not require_public, 'the established relay TCP peer is not public')
            window, = command('xdotool', 'search', '--onlyvisible', '--name', 'JWM Remote',
                              display=display).stdout.split()
            surface = screen.create_resource_object('window', int(window))

            def matches(color):
                # The owned Xvfb screens have 24-bit TrueColor visuals. Sample
                # away from the pointer and tolerate JPEG rounding.
                pixel = surface.get_image(160, 120, 1, 1, X.ZPixmap, 0xffffff).data
                order = 'little' if screen.display.info.image_byte_order == X.LSBFirst else 'big'
                rgb = int.from_bytes(pixel, order)
                return all(abs((rgb >> n & 255) - (color >> n & 255)) <= 12 for n in (0, 8, 16))

            wait_for('first desktop pixels', lambda: matches(0x2468bc), host, viewer)
            first = time.monotonic() - before
            held = X.ShiftMask | X.Button1Mask
            # Observe both modes under the same viewer actions. On the empty
            # source X server even a transient input event is a view-only failure.
            if mode == 'view-only':
                root.change_attributes(event_mask=X.KeyPressMask | X.ButtonPressMask | X.PointerMotionMask)
                origin.sync()
            command('xdotool', 'windowfocus', '--sync', window, 'mousemove', '--window', window,
                    '320', '200', 'click', '1', 'mousemove', '--window', window, '100', '100',
                    display=display)
            pressed = time.monotonic()
            command('xdotool', 'keydown', 'Shift_L', 'mousedown', '1', display=display)
            require(screen.screen().root.query_pointer().mask & held == held, 'viewer input not held')

            def received():
                point = root.query_pointer()
                return (abs(point.root_x - 200) <= 3 and abs(point.root_y - 200) <= 3
                        and point.mask & held == held)

            if mode == 'grab-input':
                wait_for('remote pointer, key and button press', received, host, viewer)
                result = f'input observed in {time.monotonic() - pressed:.3f}s'
            else:
                result = 'no input on host'
            # Keep input held until a fresh frame has crossed the link.
            changed = time.monotonic()
            paint(0xd07438)
            wait_for('changed pixels on viewer', lambda: matches(0xd07438), host, viewer)
            update = time.monotonic() - changed
            command('xdotool', 'keyup', 'Shift_L', 'mouseup', '1', display=display)
            wait_for('remote key and button release', lambda: not root.query_pointer().mask & held,
                     host, viewer)
            previous = registrations()
            command(binary, *args)
            require(viewer.wait(timeout=10) == 0, 'viewer did not close cleanly')
            wait_for('host re-registration', lambda: registrations() > previous, host, timeout=25)
            if mode == 'view-only':
                root.change_attributes(event_mask=X.NoEventMask)
                origin.sync()
                require(not origin.pending_events(), 'view-only input reached the host')
            print(f'{mode}: both TCP peers {peer} port {port}, public={public}, '
                  f'first pixels {first:.3f}s, update {update:.3f}s, {result}, host re-registered',
                  flush=True)

        wait_for('external relay registration', registrations, host, timeout=25)
        exercise('view-only')
        exercise('grab-input')
        host.terminate()
        require(host.wait(timeout=5) == 0, 'waiting host did not shut down cleanly')


def check_phone_reload(binary, mappings, key, server, relay, command, log):
    """Keep the live desktop pair on Desk while configuring its phone port."""
    opts = ('--listen', server, '--relay-key-file', key, '--phone-routes-file', mappings)
    test = ('doctor', '--phone', '--relay', f'Desk@{server}', '--relay-key-file', key)

    def reload(expected):
        before = len(log('relay'))
        relay.send_signal(signal.SIGHUP)
        wait_for(expected, lambda: expected in log('relay')[before:], relay)

    def probe(expected=None):
        reply = command(binary, *test, check=False)
        require('PIN:' not in reply.stderr and 'qr=' not in reply.stderr, 'doctor offered pairing')
        if expected is not None:
            require(reply.returncode == 1 and expected in reply.stderr, reply.stderr)
        else:
            require(reply.returncode == 0 and 'TLS 1.3' in reply.stdout and
                    f'127.0.0.1:{port}' in reply.stdout, reply.stderr or reply.stdout)

    probe('--phone-id')
    with socket.socket() as held:
        held.bind(('127.0.0.1', 0))
        held.listen()
        port = held.getsockname()[1]
        mappings.write_text(f'[phones]\nDesk = "127.0.0.1:{port}"\n')
        # A dry run must not contend with the service or open a public port.
        check = command(binary, 'relay', *opts, '--check-config')
        require('No ports opened' in check.stdout, check.stdout)
        reload('reloaded 1 phone route')
        probe('cannot bind')
    probe()
    mappings.write_text('[phones]\nDesk = "127.0.0.1:0"\n')
    check = command(binary, 'relay', *opts, '--check-config', check=False)
    require(check.returncode == 1 and 'nonzero' in check.stderr, check.stderr)
    reload('previous routes kept')
    probe()
    mappings.write_text('[phones]\n')
    reload('reloaded 0 phone routes')
    probe('--phone-id')


def check_companion(binary, source, display, route, start, command, log, relay, wrong):
    """Switch a real viewer from a private LAN transport to a waiting relay."""
    with socket.socket() as reserve:
        reserve.bind(('127.0.0.1', 0))
        lan = reserve.getsockname()
    addr = f'{lan[0]}:{lan[1]}'
    host = start('dual', 'host', '--display', source, '--capture-source', 'root',
                 '--lan-listen', addr, *route())
    wait_for('private LAN listener', lambda: 'listening on ' + addr in log('dual'), host, relay)
    wait_for('companion relay', lambda: 'registered at relay' in log('dual'), host, relay)
    options = ['connect', '--view-only', '--display', display, '--jpeg']
    failed = command(binary, *options, '--prefer-lan', addr, *route(key=wrong), check=False)
    require(failed.returncode and 'LAN connected' in failed.stderr and 'using relay' not in failed.stderr,
            'authentication error triggered a fallback')
    command(binary, 'profile', 'save', 'local-first', '--', 'connect', '--prefer-lan', addr, *route())
    saved = json.loads(command(binary, 'profile', 'show', 'local-first').stdout)
    require(saved['connection']['prefer_lan'] == addr, 'lost the local route')
    # A one-shot TCP hop lets us cut only the direct path without killing
    # the desktop, modifying firewall rules or dropping the relay.
    with socket.socket() as bridge:
        bridge.bind(('127.0.0.1', 0))
        bridge.listen()
        bridge.settimeout(8)
        endpoint = f'127.0.0.1:{bridge.getsockname()[1]}'
        toggle = [*options, '--toggle', '--prefer-lan', endpoint, '--reconnect-attempts', '2', *route()]
        viewer = start('switched', *toggle)
        downstream, _ = bridge.accept()
        bridge.close()
        with downstream, socket.create_connection(lan, timeout=4) as upstream:
            cut = threading.Event()

            def forward():
                while not cut.is_set():
                    for peer in select.select([upstream, downstream], [], [], .05)[0]:
                        data = peer.recv(65536)
                        if not data:
                            return
                        (upstream if peer is downstream else downstream).sendall(data)

            copier = threading.Thread(target=forward, daemon=True)
            copier.start()
            try:
                wait_for('LAN playback', lambda: 'connected; view-only' in log('switched'), viewer, host, relay)
                other = command(binary, *options, *route(), check=False)
                require(other.returncode and 'another viewer is already connected' in other.stderr, other.stderr)
                wait_for('relay after busy viewer', lambda: log('dual').count('registered at relay') >= 2,
                         viewer, host, relay)
            finally:
                cut.set()
                copier.join(timeout=2)
    wait_for('automatic switch to relay', lambda: log('switched').count('connected; view-only') == 2,
             viewer, host, relay)
    require('LAN unreachable; using relay' in log('switched'), log('switched'))
    command(binary, *toggle)
    require(viewer.wait(timeout=8) == 0, 'switched viewer did not stop cleanly')
    host.terminate()
    require(host.wait(timeout=6) == 0, 'dual listener did not stop')
    print('LAN preference, credential failure, shared admission and mid-session relay recovery passed.')


def run(binary, directory, *, nat=False, external_relay=None, relay_key_file=None, require_public=False):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(XDG_RUNTIME_DIR=str(directory), XDG_CONFIG_HOME=str(directory / 'config'),
               XDG_STATE_HOME=str(directory / 'state'), XDG_CACHE_HOME=str(directory / 'cache'))

    def argv(args):
        return [*prefixes.get(args[1], ()), *args] if args[0] == binary else args

    def command(*args, check=True, display=None):
        return subprocess.run(argv(args), env=env if not display else env | {'DISPLAY': display},
                              check=check, timeout=15, capture_output=True, text=True)

    def log(name):
        return (directory / f'{name}.stderr').read_text(errors='replace')

    with ExitStack() as cleanup:
        # Reserve display numbers before unsharing. The abstract X11 socket
        # is network-local, but its filesystem counterpart spans namespaces.
        source_x, source = launch()
        cleanup.callback(stop, source_x)
        viewer_x, display = launch()
        cleanup.callback(stop, viewer_x)
        address, prefixes = '127.0.0.1', {}
        if nat:
            address, prefixes, check_traffic, set_delay = isolated_networks(cleanup)

        def start(name, *args):
            stdout = cleanup.enter_context((directory / f'{name}.stdout').open('wb'))
            stderr = cleanup.enter_context((directory / f'{name}.stderr').open('wb'))
            process = subprocess.Popen(argv([binary, *args]), env=env, stdin=subprocess.PIPE,
                                       stdout=stdout, stderr=stderr)
            cleanup.callback(stop, process)
            return process

        desktop = directory / 'desk.key'
        command(binary, 'keygen', '--output', desktop)
        if external_relay:
            target = f'e2e-{secrets.token_hex(12)}@{external_relay}'
            route_args = ['--relay', target, '--relay-key-file', relay_key_file, '--key-file', desktop]
            check_existing_relay(binary, source, display, route_args, start, command, log, require_public)
            return

        relay_key, wrong = directory / 'relay.key', directory / 'wrong.key'
        for key in (relay_key, wrong):
            command(binary, 'keygen', '--output', key)
        mappings = directory / 'phones.toml'
        mappings.write_text('[phones]\n')
        relay = start('relay', 'relay', '--listen', f'{address}:0', '--relay-key-file', relay_key,
                      '--phone-routes-file', mappings)
        server = wait_for('relay listener', lambda: re.search(r'relay listening on (\S+)', log('relay')), relay)[1]
        target = f'Desk@{server}'

        def route(access=relay_key, key=desktop):
            return ['--relay', target, '--relay-key-file', access, '--key-file', key]

        host = start('host', 'host', '--display', source, '--once', '--allow-input',
                     '--capture-source', 'root', '--fixed-jpeg-quality', *route())
        registered = lambda: log('host').count('registered at relay')
        wait_for('host registration', registered, host, relay)
        require('listening on' not in log('host'), 'host unexpectedly opened a listener')

        for access, key, reason in [(wrong, desktop, 'relay authentication failed'),
                                    (relay_key, wrong, 'authenticat')]:
            result = command(binary, 'connect', '--view-only', '--display', display,
                             *route(access, key), check=False)
            require(result.returncode == 1 and reason in result.stderr, result.stderr)
        wait_for('host re-registration after wrong desktop key', lambda: registered() == 2, host, relay)
        require('authenticated session started' not in log('host'), 'invalid key consumed --once')

        command(binary, 'profile', 'init')
        command(binary, 'profile', 'save', 'desk', '--', 'connect', *route(), '--view-only')
        listed = command(binary, 'pick', '--list').stdout
        require(f'desk · Relay {target}' in listed and 'desktop unchecked' in listed, listed)
        require(registered() == 2, 'a picker probe disturbed the host')

        def control_viewer(name, current_host, *, timeout=12):
            client = start(name, 'session', '--display', display, '--control', '--jpeg',
                           '--window-size', '640x400', *route())
            events = directory / f'{name}.stdout'
            wait_for('first desktop presentation', lambda: any(
                row.get('state') == 'viewing' and row.get('catalog') and row['clipboard']['mode'] is None
                for row in records(events)), current_host, relay, client, timeout=timeout)
            window, = command('xdotool', 'search', '--onlyvisible', '--name', 'JWM Remote',
                              display=display).stdout.split()
            command('xdotool', 'windowfocus', '--sync', window, 'mousemove', '--window', window,
                    '320', '200', 'click', '1', 'mousemove', '--window', window, '100', '100', display=display)
            return client

        def moved():
            point = command('xdotool', 'getmouselocation', '--shell', display=source).stdout
            coords = dict(line.split('=', 1) for line in point.splitlines())
            return all(abs(int(coords[axis]) - 200) <= 3 for axis in ('X', 'Y'))

        viewer = control_viewer('viewer', host)
        wait_for('remote pointer movement', moved, host, relay, viewer)
        if not nat:
            check_phone_reload(binary, mappings, relay_key, server, relay, command, log)
            # A fresh input event after the reloads must reach the original desktop.
            command('xdotool', 'mousemove', '10', '10', display=source)
            window, = command('xdotool', 'search', '--onlyvisible', '--name', 'JWM Remote',
                              display=display).stdout.split()
            command('xdotool', 'mousemove', '--window', window, '140', '120',
                    'mousemove', '--window', window, '100', '100', display=display)
            wait_for('input after phone reload', moved, host, relay, viewer)
        viewer.stdin.write(b'{"command":"disconnect","request":1}\n')
        viewer.stdin.flush()
        require(viewer.wait(timeout=10) == 0 and host.wait(timeout=10) == 0,
                'viewer or --once host did not close cleanly')

        # A persistent host should find the same route again after losing its
        # waiting connection. No active desktop is resumed on the server.
        standby = start('standby', 'host', '--display', source, '--capture-source', 'root',
                        '--allow-input', *route())
        registrations = lambda: log('standby').count('registered at relay')
        wait_for('persistent host registration', registrations, standby, relay)
        relay.terminate()
        require(relay.wait(timeout=5) == 0, 'relay did not shut down cleanly')
        relay = start('restarted', 'relay', '--listen', server, '--relay-key-file', relay_key)
        wait_for('host recovery after relay restart', lambda: registrations() >= 2, standby, relay)
        toggle = ['connect', '--toggle', '--view-only', '--display', display, '--jpeg', *route()]
        toggled = start('toggle', *toggle)
        history = directory / 'state/jwm/remote-peers'
        outbound = history / 'outbound.json'
        wait_for('relayed viewer history', outbound.exists, standby, relay, toggled)
        require([entry['target'] for entry in json.loads(outbound.read_text())['peers']]
                == [f'relay:{target}'], 'relay route was misidentified in history')
        command(binary, *toggle)
        require(toggled.wait(timeout=8) == 0, 'relay viewer toggle did not close cleanly')
        require('connected; view-only' in log('toggle'), 'view-only viewer gained control')
        wait_for('persistent host ready for another viewer', lambda: registrations() >= 3, standby, relay)
        require(not (history / 'inbound.json').exists(), 'relay server was recorded as a direct peer')
        if nat:
            from Xlib import X
            from Xlib import display as xdisplay

            # At 1.8s RTT the desktop handshake alone takes over five seconds.
            set_delay(450)
            client = control_viewer('held', standby, timeout=25)
            # Observe host state before releasing the viewer's local keys.
            session = xdisplay.Display(source)
            cleanup.callback(session.close)
            root = session.screen().root
            held = X.ShiftMask | X.Button1Mask
            command('xdotool', 'keydown', 'Shift_L', 'mousedown', '1', display=display)
            wait_for('remote held inputs', lambda: root.query_pointer().mask & held == held,
                     standby, relay, client)
            relay.kill()
            relay.wait(timeout=5)
            wait_for('release after relay loss', lambda: not root.query_pointer().mask & held,
                     standby, timeout=3)
            require(client.wait(timeout=8) == 1, 'viewer missed abrupt transport loss')
            command('xdotool', 'keyup', 'Shift_L', 'mouseup', '1', display=display)
            check_traffic()
        standby.terminate()
        require(standby.wait(timeout=5) == 0, 'waiting host did not shut down cleanly')
        if not nat:
            check_companion(binary, source, display, route, start, command, log, relay, wrong)
        for path in directory.glob('*.stderr'):
            for key in (desktop, relay_key, wrong):
                require(key.read_bytes().strip() not in path.read_bytes(), 'key material in logs')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--nat', action='store_true',
                      help='isolate desktops behind separate NATs at 80 ms and 1800 ms RTT')
    mode.add_argument('--external-relay', metavar='HOST[:PORT]',
                      help='test an existing private relay using a random routing ID')
    parser.add_argument('--relay-key-file', type=Path, help='existing relay access key, read by jwm-remote')
    parser.add_argument('--require-public', action='store_true',
                        help='fail unless both desktops connect to a public TCP peer')
    args = parser.parse_args()
    if args.external_relay is not None and (not args.external_relay or '@' in args.external_relay):
        parser.error('use --external-relay HOST[:PORT] without a routing ID')
    if bool(args.external_relay) != bool(args.relay_key_file):
        parser.error('--external-relay and --relay-key-file must be supplied together')
    if args.require_public and not args.external_relay:
        parser.error('--require-public needs --external-relay')
    with tempfile.TemporaryDirectory(prefix='jwm-relay-test-') as name:
        work = Path(name)
        try:
            run(args.binary.resolve(), work, nat=args.nat, external_relay=args.external_relay,
                relay_key_file=args.relay_key_file, require_public=args.require_public)
        except Exception:
            for path in sorted(work.glob('*.stderr')):
                print(path.name, path.read_text(errors='replace')[-2500:], file=sys.stderr)
            raise
        print('Relay desktop authentication, presentation, input and shutdown passed.')
        if args.nat:
            print('Both NATs carried traffic. The 1800 ms RTT session released held inputs on relay loss.')
