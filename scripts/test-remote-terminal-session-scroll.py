#!/usr/bin/env python3
"""Compare real mirror PTY output during scrolling. Requires Linux and pexpect.

Each build runs with a private synthetic source, temporary home and private
Unix sockets. No display, existing terminal service or network is needed.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess as sp
import tempfile
import threading
import time

import pexpect


fixture = runpy.run_path(str(Path(__file__).with_name('test-remote-terminal-session-stream.py')))
ROWS, COLS, STEPS = 40, 120, 12
POSITION = re.compile(rb'\x1b\[(\d+);1H\x1b\[(2K|\d+M)')
SGR = re.compile(rb'\x1b\[[0-9;]*m')


def grid(first, cursor=False):
    rows = []
    for i in range(first, first + ROWS):
        row = fixture['row'](i)
        row[-1][0] = f' OK {i:05d}'
        rows.append(row)
    if cursor:
        rows[9][1][1] = 196
        rows[19][0][3] |= 16
    return dict(rows=rows, cols=COLS, history=0, generation=1, writable=False,
                alternate=False, revision=f'{first:016x}', clipped=False)


def apply_output(lines, data, initial=False):
    """Replay the mirror's absolute whole-line writes and delete-lines commands."""
    commands = list(POSITION.finditer(data))
    assert commands, data[:80]
    prefix = data[:commands[0].start()]
    if initial:
        assert prefix.endswith(b'\x1b[2J')
    else:
        assert not prefix, prefix
    deletes = 0
    for i, command in enumerate(commands):
        y = int(command[1]) - 1
        assert 0 <= y <= ROWS
        end = commands[i + 1].start() if i + 1 < len(commands) else len(data)
        payload = data[command.end():end]
        if command[2] == b'2K':
            assert b'\x1b' not in SGR.sub(b'', payload), payload
            lines[y] = payload
        else:
            count = int(command[2][:-1])
            assert y == 1 and 0 < count <= ROWS and not payload
            del lines[y:y + count]
            lines.extend([b''] * count)
            deletes += 1
    return deletes


def run(binary, work, term):
    env = dict(PATH=os.defpath, LANG='C.UTF-8', TERM=term,
               HOME=str(work), XDG_RUNTIME_DIR=str(work))
    cli = [str(binary), 'terminal', 'session']
    pane = dict(app='frost', id='c' * 32, label='滚屏测试', pid=os.getpid(), number=1, writable=False)
    frame = grid(0)
    idle = threading.Event()

    def source(peer):
        for req, _ in fixture['packets'](peer):
            current = frame
            if req['op'] == 'list' or (req['op'] == 'read' and not req['pane']):
                reply = dict(status='catalog', panes=[pane])
            else:
                assert req['op'] == 'read' and req['pane'] == pane['id'], req['op']
                if req['known'] == current['revision']:
                    idle.set()
                    reply = dict(status='unchanged')
                else:
                    reply = dict(status='frame', frame=current)
            fixture['send'](peer, reply)

    def call(*args):
        return json.loads(sp.check_output([*cli, *args, '--json'], cwd=work, env=env,
                                          stdin=sp.DEVNULL, timeout=6))

    with ExitStack() as stack:
        broker = stack.enter_context(sp.Popen([*cli, 'serve', '--apps', 'frost'],
                                              env=env, cwd=work, stdin=sp.DEVNULL))
        stack.callback(broker.terminate)
        path = work / 'jterm-remote-v1/frost.sock'
        deadline = time.monotonic() + 6
        while not path.is_socket():
            assert time.monotonic() < deadline and broker.poll() is None
            time.sleep(.02)
        src = stack.enter_context(socket.socket(socket.AF_UNIX))
        src.connect(str(path))
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=1))
        worker = pool.submit(source, src)
        stack.callback(worker.result, timeout=3)
        stack.callback(src.shutdown, socket.SHUT_RDWR)
        while not call('list')['panes']:
            assert time.monotonic() < deadline
            time.sleep(.02)
        sid = call('share', pane['id'], '--role', 'view')['id']
        child = stack.enter_context(pexpect.spawn(
            cli[0], cli[1:] + ['mirror', sid, '--name', 'Ember'],
            cwd=str(work), env=env, dimensions=(ROWS + 1, COLS), echo=False, timeout=6))
        lines = [b''] * (ROWS + 1)
        snapshots = []
        total = deletes = first = 0
        # Compare extra cases separately from the 12 single-line measurements.
        # Include larger shifts, simultaneous colour/cursor edits and full replacement.
        for step, jump in enumerate([0] + [1] * STEPS + [3, 2, 1, ROWS]):
            first += jump
            frame = grid(first, cursor=jump == 2)
            marker = frame['rows'][-1][-1][0].encode() + b'\x1b[0m'
            child.expect_exact(marker)
            data = child.before + child.after
            count = apply_output(lines, data, initial=step == 0)
            for y, row in enumerate(frame['rows'], 1):
                expected = ''.join(run[0] for run in row)
                assert SGR.sub(b'', lines[y]).decode() == expected, (step, y, lines[y])
            snapshots.append(tuple(lines[1:]))
            if step == 0:
                header = lines[0]
                assert header and b'38;5;12m' in lines[1]
                idle.clear()
                assert idle.wait(5), 'mirror did not settle after initial paint'
            else:
                assert lines[0] == header, 'scroll moved the top bar'
                if step <= STEPS:
                    total += len(data)
                    deletes += count
        child.sendcontrol('q')
        child.expect(pexpect.EOF)
        child.close()
        assert child.exitstatus == 0
        call('stop', sid)
        return total, deletes, snapshots


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path, required=True)
    parser.add_argument('--baseline', type=Path, required=True)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    os.umask(0o077)

    def measure(path, term="xterm-256color"):
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp:
            return run(path.resolve(), Path(tmp), term)

    old, old_deletes, reference = measure(args.baseline)
    new, new_deletes, current = measure(args.jwm_remote)
    for step, (before, after) in enumerate(zip(reference, current, strict=True)):
        for y, (a, b) in enumerate(zip(before, after, strict=True), 2):
            assert a == b, (step, y, a, b)
    print(f'ok  {len(current)} identical ANSI grids, stable top bar, CJK, style and cursor changes')
    print(f'{COLS}x{ROWS} body, {STEPS} one-line scrolls, delete-lines {old_deletes} -> {new_deletes}')
    print(f'mirror PTY output  {old} -> {new} bytes  {1-new/old:.2%} saved')
    if not args.jwm_remote.samefile(args.baseline) and old_deletes == 0:
        assert new_deletes and new < old

    plain, commands, fallback = measure(args.jwm_remote, "unknown")
    assert commands == 0 and fallback == reference
    print(f'ok  unknown terminal, {len(fallback)} identical ANSI grids, no delete-lines, {plain} bytes')
