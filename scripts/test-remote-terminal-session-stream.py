#!/usr/bin/env python3
"""Measure four followers of a private synthetic pane. No display or network needed."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import subprocess as sp
import tempfile
import threading
import time


def send(peer, packet):
    data = json.dumps(packet).encode()
    peer.sendall(len(data).to_bytes(4, 'big') + data)


def packets(peer):
    with peer.makefile('rb') as reader:
        while header := reader.read(4):
            size = int.from_bytes(header, 'big')
            assert 0 < size <= 512 * 1024
            yield json.loads(reader.read(size)), size + 4


def row(i):
    return [[f'{i:05} ', 3, -1, 1], ['终端 ', 12, -1, 0],
            [f'job {i % 7}  ' + 'x' * 84, -1, -1, 0], [' OK', 2, -1, 0]]


def run(binary, work, stream, readers):
    env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=str(work), XDG_RUNTIME_DIR=str(work))
    cli = [str(binary), 'terminal', 'session']
    pane = dict(app='frost', id='c' * 32, label='演示', pid=os.getpid(), number=1, writable=True)
    data = work / 'jterm-remote-v1'
    frame = dict(rows=[row(i) for i in range(96)], cols=120, history=24, generation=1,
                 writable=True, alternate=False, revision='0' * 16, clipped=False, history_cursor='older')
    totals = {}
    turn = 0

    def source(peer):
        for req, _ in packets(peer):
            current = frame
            if req['op'] == 'list':
                reply = dict(status='catalog', panes=[pane])
            elif req['op'] == 'write':
                assert req['pane'] == pane['id'] and req['input']['text'] == 'x'
                reply = dict(status='accepted')
            elif req['op'] == 'read' and not req['pane']:
                reply = dict(status='workspace', panes=[pane], windows=[], tabs=[])
            else:
                assert req['op'] == 'read' and req['pane'] == pane['id'], req['op']
                reply = (dict(status='unchanged') if req['known'] == current['revision']
                         else dict(status='frame', frame=current))
            send(peer, reply)

    def cli_json(*args):
        return json.loads(sp.check_output([*cli, *args, '--json'], cwd=work, env=env, timeout=5))

    with ExitStack() as stack:
        broker = stack.enter_context(sp.Popen([*cli, 'serve', '--apps', 'frost', '--allow-input'],
                                              env=env, cwd=work, stdin=sp.DEVNULL))
        stack.callback(broker.terminate)

        def connect(name):
            peer = stack.enter_context(socket.socket(socket.AF_UNIX))
            peer.connect(str(data / name))
            return peer

        deadline = time.monotonic() + 6
        while not (data / 'frost.sock').is_socket():
            assert time.monotonic() < deadline
            time.sleep(.02)
        src = connect('frost.sock')
        worker = threading.Thread(target=source, args=(src,), daemon=True)
        worker.start()
        stack.callback(worker.join, 2)
        stack.callback(src.shutdown, socket.SHUT_RDWR)
        while not cli_json('list')['panes']:
            assert time.monotonic() < deadline
            time.sleep(.02)
        sid = cli_json('share', pane['id'], '--role', 'edit')['id']
        peers = []
        names = ['Anvil', 'Forge', 'Ember', 'Aether']
        proposals = []

        def exchange(index, op, **args):
            peer, replies, _ = peers[index]
            send(peer, dict(op=op, **args))
            return next(replies)

        for i, name in enumerate(names):
            peer = connect('frost.sessions')
            peer.settimeout(5)
            peers.append((peer, packets(peer), {}))
            state, _ = exchange(i, 'join', id=sid, role='edit', name=name)
            assert state['status'] == 'state' and state['frame'] == frame
            peers[i][2].update(state)

        def poll(i, measure=None, prefix=None):
            state = peers[i][2]
            old = state['frame']
            if prefix is None:
                prefix = 'jterm-sync-v1:' if stream else ''
            reply, size = exchange(i, 'poll', known=prefix + old['revision'])
            if measure:
                totals[measure] = totals.get(measure, 0) + size
            status = reply['status']
            if status == 'update':
                assert stream and prefix == 'jterm-sync-v1:' and reply['base'] == old['revision']
                slots = reply.get('slots', [])
                if slots:
                    fresh = iter(reply['frame']['rows'])
                    used = [slot for slot in slots if slot != 255]
                    assert len(used) == len(set(used))
                    reply['frame']['rows'] = [next(fresh) if slot == 255 else old['rows'][slot]
                                               for slot in slots]
                    assert next(fresh, None) is None
                if measure:
                    assert 'proposals' not in reply
                    if measure != 'replace':
                        assert slots
            elif status == 'state':
                assert not stream or prefix != 'jterm-sync-v1:'
            else:
                assert status == 'unchanged', status
            if status != 'unchanged':
                if reply.get('frame') is None:
                    reply.pop('frame', None)
                state.update(reply)
            assert state['id'] == sid and state['members'] == names and state['role'] == 'edit'
            state['frame'].setdefault('history_cursor', '')
            assert state['frame'] == frame and state['turn'] == turn
            assert state['proposals'] == proposals

        def step(rows, measure=None, readers=range(4), **changes):
            nonlocal frame
            rev = int(frame['revision'], 16) + 1
            frame = dict(frame, revision=f'{rev:016x}', rows=rows, **changes)
            time.sleep(.025)  # exceed the broker's shared projection window
            for i in readers:
                poll(i, measure)

        for i in range(4):
            poll(i)
        for i in range(12):
            step(frame['rows'][:-1] + [row(100 + i)], 'tail')
        for i in range(4):
            text = str(i) * 2048
            assert exchange(i, 'propose', text=text, turn=0)[0]['status'] == 'ok'
            proposals.append(dict(id=i + 1, author=names[i], text=text, turn=0))
        for i in range(4):
            poll(i)
        for i in range(12):
            step(frame['rows'][1:] + [row(200 + i)], 'scroll')
        # A one-shot member and a consumed write lease must not cause
        # unchanged drafts to be sent back to the editor on every key.
        assert cli_json('snapshot', sid)['proposals'] == proposals
        for i in range(12):
            assert exchange(0, 'write', turn=turn, generation=1, alternate=False,
                            input=dict(kind='text', text='x', submit=False))[0]['status'] == 'ok'
            turn += 1
            step(frame['rows'][:-1] + [row(300 + i)], 'typing')
        for i in range(3):
            step([row(1000 + 100 * i + j) for j in range(96)], 'replace')
        # A lagging reader, duplicate rows, a cursor-only edit, resize and alternate screen.
        step([row(5)] * 70 + [[]], readers=range(3))
        marked = row(5)
        marked[0][3] |= 16
        step([row(5)] * 69 + [marked, []])
        step(frame['rows'], cols=130)
        step(frame['rows'][24:], history=0, alternate=True, history_cursor='')
        step([row(6)], alternate=False)
        for p in proposals:
            assert exchange(0, 'resolve', id=p['id'])[0]['status'] == 'ok'
        proposals.clear()
        for i in range(4):
            poll(i)
            poll(i, prefix='invite-sync-v1:')  # an older invitation host forwards this verbatim
            poll(i, prefix='')
        # Inspect the public NDJSON on *real* old and new clients. Each
        # watch process must see complete snapshots, even across a scroll.
        logs = []
        for i, reader in enumerate(readers):
            path = work / f'watch-{i}.ndjson'
            with path.open('wb') as log:
                watcher = stack.enter_context(sp.Popen(
                    [str(reader), 'terminal', 'session', 'watch', sid, '--name', f'watch-{i}'],
                    env=env, cwd=work, stdin=sp.DEVNULL, stdout=log))
            stack.callback(watcher.terminate)
            logs.append((watcher, path))

        def snapshots():
            for watcher, path in logs:
                deadline = time.monotonic() + 4
                while True:
                    assert watcher.poll() is None, 'watch ended prematurely'
                    lines = path.read_bytes().split(b'\n')[:-1]
                    if lines:
                        latest = json.loads(lines[-1])
                        grid = latest['frame']
                        if grid['revision'] == frame['revision'] and latest['proposals'] == proposals:
                            grid.setdefault('history_cursor', '')
                            assert grid == dict(frame, writable=latest['role'] == 'edit')
                            assert 'slots' not in latest and 'base' not in latest
                            break
                    assert time.monotonic() < deadline, 'missing watch snapshot'
                    time.sleep(.025)

        snapshots()
        step([row(i) for i in range(96)], readers=[])
        snapshots()
        assert exchange(0, 'propose', text='keep', turn=0)[0]['status'] == 'ok'
        proposals.append(dict(id=5, author=names[0], text='keep', turn=0))
        snapshots()
        step(frame['rows'][1:] + [row(100)], readers=[])
        snapshots()
        assert exchange(0, 'resolve', id=5)[0]['status'] == 'ok'
        proposals.clear()
        snapshots()
        print(f'ok  {len(readers)} watch clients reconstructed complete NDJSON')
        cli_json('stop', sid)
        print('ok  full grid, style, cursor, scroll, skipped polls, resize, alternate, proposals, legacy')
        return totals


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path, required=True)
    parser.add_argument('--baseline', type=Path)
    parser.add_argument('--legacy', action='store_true', help='measure plain polls only')
    args = parser.parse_args()
    if not __debug__ or (args.legacy and args.baseline):
        parser.error('requires assertions and at most one of --legacy and --baseline')
    os.umask(0o077)

    def measure(path, stream):
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp:
            readers = [args.jwm_remote.resolve()]
            if args.baseline:
                readers.append(args.baseline.resolve())
            result = run(path.resolve(), Path(tmp), stream, readers)
        print('stream' if stream else 'legacy', 'reply bytes', result)
        return result

    current = measure(args.jwm_remote, not args.legacy)
    if args.baseline:
        previous = measure(args.baseline, False)
        for case in previous:
            ratio = current[case] / previous[case]
            print(f'{case}  {previous[case]} -> {current[case]} bytes  {1-ratio:.2%} saved')
            assert ratio < (.05 if case != 'replace' else 1.01)
