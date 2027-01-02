#!/usr/bin/env python3
"""Measure a real NDJSON agent's write-to-echo path with a delayed lock monitor.

Uses an isolated runtime, a synthetic echoing pane and no network. A v1 binary
is optional for comparing both directions of the version transition.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import socket
import socketserver
import statistics
import subprocess as sp
import tempfile
import threading
import time

import pexpect

fixture = runpy.run_path(str(Path(__file__).with_name('test-remote-terminal-session-continuity.py')))


class Monitor(socketserver.StreamRequestHandler):
    def handle(self):
        for line in self.rfile:
            assert json.loads(line) == {'query': 'get_system_ui'}
            self.server.checks += 1
            time.sleep(self.server.delay)
            locked = self.server.locked
            ui = dict(active=locked, kind='lock_screen' if locked else None)
            self.wfile.write(json.dumps(dict(success=True, data=ui)).encode() + b'\n')


def measure(host, guest, delay, count, combined):
    with tempfile.TemporaryDirectory(prefix='jts-echo-', dir='/tmp') as tmp, ExitStack() as stack:
        root = Path(tmp)
        env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=tmp, XDG_RUNTIME_DIR=tmp)
        cli = [str(host), 'terminal', 'session']
        pane = dict(app='frost', id='c' * 32, label='echo', pid=os.getpid(), number=1, writable=True)
        writes = []
        wm = stack.enter_context(socketserver.ThreadingUnixStreamServer(str(root / 'jwm-ipc.sock'), Monitor))
        wm.checks, wm.delay, wm.locked = 0, 0, False
        threading.Thread(target=wm.serve_forever, daemon=True).start()
        stack.callback(wm.shutdown)
        broker = stack.enter_context(sp.Popen([*cli, 'serve', '--apps', 'frost', '--allow-input'],
                                              cwd=tmp, env=env, stdin=sp.DEVNULL))
        stack.callback(broker.terminate)
        path = root / 'jterm-remote-v1/frost.sock'
        fixture['wait'](path.is_socket)
        peer = stack.enter_context(socket.socket(socket.AF_UNIX))
        peer.connect(str(path))
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=1))
        worker = pool.submit(fixture['emulate'], peer, pane, writes)
        stack.callback(worker.result, timeout=3)
        stack.callback(peer.shutdown, socket.SHUT_RDWR)

        def call(*args):
            return json.loads(sp.check_output([*cli, *args, '--json'], env=env, cwd=tmp, timeout=6))

        fixture['wait'](lambda: call('list')['panes'] == [pane])
        sid = call('share', pane['id'], '--role', 'edit')['id']
        with pexpect.spawn(str(guest), ['terminal', 'session', 'agent', sid, '--name', 'Echo'],
                           env=env, cwd=tmp, encoding='utf-8', echo=False, timeout=6) as child:
            child.delaybeforesend = None
            agent = fixture['Agent'](child)
            agent.command('propose', text='ready', turn=0)
            agent.until(lambda s: len(s['proposals']) == 1)
            wm.delay = delay
            durations, queries = [], []
            for n in range(1, count + 1):
                before = wm.checks
                start = time.monotonic()
                agent.write('x')
                agent.until(lambda s: s['turn'] == n)
                durations.append((time.monotonic() - start) * 1000)
                queries.append(wm.checks - before)
                assert agent.state['frame']['rows'][0][0][0] == 'shared ' + 'x' * n
                assert len(writes) == n and agent.state['proposals'][0]['text'] == 'ready'
            # Allow for an occasional slow pane falling back to a normal poll.
            expected = 1 if combined else 2
            assert min(queries) >= expected and statistics.median(queries) == expected, queries
            print(f'{count} inputs, lock delay {delay*1000:.0f} ms, median checks {expected}, '
                  f'median input to echo {statistics.median(durations):.1f} ms')
            wm.delay = 0
            wm.locked = True
            agent.write('blocked', denied=True)
            child.expect(pexpect.EOF)
            assert not call('list')['sessions'] and len(writes) == count


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', required=True, type=Path)
    parser.add_argument('--baseline', type=Path, help='previous v1 stream-aware binary')
    parser.add_argument('--delay-ms', type=int, default=80)
    parser.add_argument('--count', type=int, default=9)
    args = parser.parse_args()
    if not __debug__ or not 1 <= args.delay_ms <= 1000 or not 1 <= args.count <= 64:
        parser.error('requires assertions, 1..1000 ms, 1..64 iterations')
    new = args.jwm_remote.resolve()
    runs = [('current', new, new, True)]
    if args.baseline:
        old = args.baseline.resolve()
        runs = [('baseline', old, old, False), ('old host', old, new, False),
                ('old client', new, old, False)] + runs
    for name, host, guest, fast in runs:
        print(name, end='  ', flush=True)
        measure(host, guest, args.delay_ms / 1000, args.count, fast)
