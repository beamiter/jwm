#!/usr/bin/env python3
"""Exercise the headless relay, desktop authentication and input on two owned Xvfb servers."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tempfile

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
        # 20 ms each way per leg gives a desktop-to-desktop RTT of 80 ms.
        for ns, name in ((router, wan), (None, uplink)):
            execute(ns, 'tc', 'qdisc', 'add', 'dev', name, 'root', 'netem', 'delay', '20ms')

    def check_traffic():
        for router in routers:
            rules = execute(router, 'nft', 'list', 'chain', 'ip', 'nat', 'postrouting')
            require(re.search(r'counter packets [1-9]', rules), 'a desktop bypassed its NAT')

    host, viewer = desktops
    return server, {'host': host, 'connect': viewer, 'session': viewer, 'pick': viewer}, check_traffic


def run(binary, directory, *, nat=False):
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
            address, prefixes, check_traffic = isolated_networks(cleanup)

        def start(name, *args):
            stdout = cleanup.enter_context((directory / f'{name}.stdout').open('wb'))
            stderr = cleanup.enter_context((directory / f'{name}.stderr').open('wb'))
            process = subprocess.Popen(argv([binary, *args]), env=env, stdin=subprocess.PIPE,
                                       stdout=stdout, stderr=stderr)
            cleanup.callback(stop, process)
            return process

        desktop, relay_key, wrong = [directory / name for name in ('desk.key', 'relay.key', 'wrong.key')]
        for key in (desktop, relay_key, wrong):
            command(binary, 'keygen', '--output', key)
        relay = start('relay', 'relay', '--listen', f'{address}:0', '--relay-key-file', relay_key)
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

        def control_viewer(name, current_host):
            client = start(name, 'session', '--display', display, '--control', '--jpeg',
                           '--window-size', '640x400', *route())
            events = directory / f'{name}.stdout'
            wait_for('first desktop presentation', lambda: any(
                row.get('state') == 'viewing' and row.get('catalog') and row['clipboard']['mode'] is None
                for row in records(events)), current_host, relay, client)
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
            # Cut an active connection with keys held. Observe server-side
            # input state directly, before releasing the viewer's local keys.
            from Xlib import X, display as xdisplay
            client = control_viewer('held', standby)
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
        for path in directory.glob('*.stderr'):
            for key in (desktop, relay_key, wrong):
                require(key.read_bytes().strip() not in path.read_bytes(), 'key material in logs')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--nat', action='store_true',
                        help='isolate both desktops behind separate Linux NATs with 80 ms RTT')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-relay-test-') as name:
        work = Path(name)
        try:
            run(args.binary.resolve(), work, nat=args.nat)
        except Exception:
            for path in sorted(work.glob('*.stderr')):
                print(path.name, path.read_text(errors='replace')[-2500:], file=sys.stderr)
            raise
        print('Relay desktop authentication, presentation, input and shutdown passed.')
        if args.nat:
            print('Both NATs carried traffic. Held inputs were released on abrupt relay loss.')
