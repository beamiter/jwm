#!/usr/bin/env python3
"""Verify focus handoff across real interactive mirrors and an NDJSON agent.

Requires Linux and pexpect. Run with --expiry to check renewal followed by
30 seconds of inactivity. Only a temporary home and private Unix sockets
are used. The simulated Frost pane records input instead of executing it.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import socketserver
import threading
import subprocess as sp
import tempfile
import time

import pexpect


def wait(check):
    deadline = time.monotonic() + 6
    while not check():
        assert time.monotonic() < deadline, 'private pane did not reach expected state'
        time.sleep(.04)


def emulate(peer, pane, writes):
    with peer.makefile('rb') as reader:
        while header := reader.read(4):
            req = json.loads(reader.read(int.from_bytes(header, 'big')))
            if req['op'] == 'list':
                reply = dict(status='catalog', panes=[pane])
            elif req['op'] == 'read' and not req['pane']:
                reply = dict(status='workspace', panes=[pane], windows=[], tabs=[],
                             chords=[pane['id']] if req['known'] == 'jterm-chords-v1' else [])
            elif req['op'] == 'read':
                assert req['pane'] == pane['id']
                revision = f'{len(writes):016x}'
                text = 'shared ' + ''.join(item.get('text', '') for item in writes)
                frame = dict(rows=[[[text, -1, -1, 0]]], cols=80, history=0,
                             generation=1, revision=revision, writable=True,
                             alternate=False, clipped=False)
                reply = (dict(status='unchanged') if req['known'] == revision
                         else dict(status='frame', frame=frame))
            else:
                assert req['op'] == 'write' and req['pane'] == pane['id']
                writes.append(req['input'])
                reply = dict(status='accepted')
            data = json.dumps(reply).encode()
            peer.sendall(len(data).to_bytes(4, 'big') + data)


class Agent:
    """Keep receipts in order even when a state change arrives first."""
    def __init__(self, process):
        self.process = process
        self.line = 0
        self.state = self.read()
        assert self.state['status'] == 'state'

    def read(self, timeout=6):
        self.process.expect_exact('\n', timeout=timeout)
        return json.loads(self.process.before)

    def until(self, condition, timeout=6):
        deadline = time.monotonic() + timeout
        while not condition(self.state):
            remaining = deadline - time.monotonic()
            assert remaining > 0, self.state
            self.state = self.read(remaining)
            assert self.state['status'] == 'state', self.state

    def submit(self, op, **fields):
        self.process.sendline(json.dumps(dict(op=op, **fields)))
        self.line += 1
        receipt = self.read()
        while receipt['status'] == 'state':
            self.state = receipt
            receipt = self.read()
        assert receipt['line'] == self.line, receipt
        return receipt

    def command(self, op, *, denied=False, **fields):
        receipt = self.submit(op, **fields)
        assert receipt['status'] == ('error' if denied else 'ok'), receipt

    def write(self, text, *, denied=False):
        frame = self.state['frame']
        self.command('write', turn=self.state['turn'], generation=frame['generation'],
                     alternate=frame['alternate'], denied=denied,
                     input=dict(kind='text', text=text, submit=False))


def run(binary, work, expiry):
    env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=str(work), XDG_RUNTIME_DIR=str(work))
    cli = [str(binary), 'terminal', 'session']
    pane = dict(app='frost', id='c' * 32, label='测试', pid=os.getpid(), number=1, writable=True)
    writes = []

    def call(*args):
        return json.loads(sp.check_output([*cli, *args, '--json'], cwd=work, env=env,
                                          stdin=sp.DEVNULL, timeout=6))

    def start(kind, sid):
        # Deliberately give all three connections the same display name.
        return pexpect.spawn(cli[0], cli[1:] + [kind, sid, '--name', 'Ember'],
                             cwd=str(work), env=env, encoding='utf-8', timeout=6,
                             dimensions=(24, 140), echo=False)

    def quit_mirror(child):
        child.sendcontrol('q')
        child.expect(pexpect.EOF)
        child.close()
        assert child.exitstatus == 0

    def collaboration(sid):
        with start('mirror', sid) as a, start('mirror', sid) as b, start('agent', sid) as proc:
            for mirror in (a, b):
                mirror.expect_exact('直接输入')
            agent = Agent(proc)
            agent.until(lambda s: s['members'].count('Ember') == 3)
            other = dict(holder='Ember', mine=False)
            mine = dict(holder='Ember', mine=True)
            a.sendcontrol('t')
            agent.until(lambda s: s.get('focus') == other)
            a.expect_exact('专注输入')
            b.expect_exact('Ember 专注中')
            for acquire in (True, False):
                agent.command('focus', acquire=acquire, denied=True)
            agent.write('blocked', denied=True)
            agent.command('propose', text='agent idea', turn=agent.state['turn'])
            b.send('blocked\r')
            b.sendcontrol('g')
            b.expect_exact('返回镜像')
            b.send('镜像建议\r')
            agent.until(lambda s: {p['text'] for p in s['proposals']} == {'agent idea', '镜像建议'})
            assert agent.state['focus'] == other and not writes
            b.sendcontrol('g')
            b.expect_exact('Ember 专注中')
            a.send('主笔')
            agent.until(lambda s: '主笔' in s['frame']['rows'][0][0][0])
            assert writes == [dict(kind='text', text='主笔', submit=False)], writes
            print('ok  same-name mirrors and agent, competing writes denied, proposals live')

            a.sendcontrol('t')
            agent.until(lambda s: not s.get('focus'))
            b.expect_exact('直接输入')
            b.sendcontrol('t')
            agent.until(lambda s: s.get('focus') == other)
            b.expect_exact('专注输入')
            a.expect_exact('Ember 专注中')
            quit_mirror(b)
            agent.until(lambda s: not s.get('focus') and len(s['members']) == 2)
            a.expect_exact('直接输入')
            print('ok  Ctrl+T release, another mirror takes focus, detach releases immediately')

            agent.command('focus', acquire=True)
            agent.until(lambda s: s.get('focus') == mine)
            agent.write('agent')
            agent.until(lambda s: 'agent' in s['frame']['rows'][0][0][0])
            assert writes[1:] == [dict(kind='text', text='agent', submit=False)], writes
            a.expect_exact('Ember 专注中')
            agent.command('focus', acquire=False)
            agent.until(lambda s: not s.get('focus'))
            a.expect_exact('直接输入')
            if expiry:
                a.sendcontrol('t')
                agent.until(lambda s: s.get('focus') == other)
                time.sleep(3)
                renewed = time.monotonic()
                a.send('renew')
                agent.until(lambda s: 'renew' in s['frame']['rows'][0][0][0])
                assert agent.state['focus'] == other
                agent.until(lambda s: not s.get('focus'), timeout=35)
                assert time.monotonic() - renewed >= 29.8
                print('ok  successful typing renews focus, idle polls do not extend 30-second limit')

            agent.command('focus', acquire=True)
            agent.until(lambda s: s.get('focus') == mine)
            a.expect_exact('Ember 专注中')
            proc.sendeof()
            proc.expect(pexpect.EOF)
            a.expect_exact('直接输入')
            a.send('back')
            wait(lambda: writes[-1].get('text') == 'back')
            quit_mirror(a)
            expected = ['主笔', 'agent'] + (['renew'] if expiry else []) + ['back']
            assert writes == [dict(kind='text', text=t, submit=False) for t in expected], writes
            print('ok  NDJSON focus, explicit release, EOF handoff, no replay of blocked keys')

    def gated(sid):
        before = list(writes)
        with start('agent', sid) as proc:
            agent = Agent(proc)
            agent.command('focus', acquire=True)
            agent.until(lambda s: s.get('focus', {}).get('mine'))
            old = agent.state
            turn = old['turn']
            revision = old['frame']['revision']
            status = call('pause', sid)
            assert status['input_paused'] and status['focus'] is None
            agent.until(lambda s: not s['frame']['writable'])
            assert agent.state['frame']['revision'] == revision
            assert not agent.state.get('focus') and agent.state['turn'] == turn + 1
            agent.command('control', id=sid, action=dict(kind='resume'), denied=True)
            agent.command('focus', acquire=True, denied=True)
            agent.command('propose', text='paused-idea', turn=turn)
            agent.write('never', denied=True)
            def chord(n, denied):
                agent.command('write', turn=n, generation=1, alternate=False, denied=denied,
                              input=dict(kind='chord', key='left', shift=True, ctrl=True))
            chord(turn + 1, True)
            assert writes == before
            assert not call('resume', 'frost')['input_paused']
            agent.until(lambda s: s['frame']['writable'])
            assert agent.state['frame']['revision'] == revision and agent.state['turn'] == turn + 2
            chord(turn, True)
            chord(turn + 1, True)
            chord(turn + 2, False)
            agent.until(lambda s: s['turn'] == turn + 3)
            assert call('chord', sid, 'f12', '--alt', '--turn', str(turn + 3)) == {'status': 'ok'}
            assert writes == before + [dict(kind='chord', key='left', shift=True, ctrl=True, alt=False),
                                       dict(kind='chord', key='f12', shift=False, ctrl=False, alt=True)]
            print('ok  static frame, owner-only gate, fresh turns, agent and CLI chords')

    def race(sid):
        with start('agent', sid) as one, start('agent', sid) as two:
            agents = [Agent(one), Agent(two)]
            for agent in agents:
                agent.until(lambda s: len(s['members']) == 2)
            with ThreadPoolExecutor(max_workers=2) as racers:
                receipts = list(racers.map(lambda a: a.submit('focus', acquire=True), agents))
            results = [r['status'] for r in receipts]
            assert sorted(results) == ['error', 'ok'], receipts
            winner, other = (agents[results.index(status)] for status in ('ok', 'error'))
            winner.until(lambda s: s.get('focus', {}).get('mine') is True)
            other.until(lambda s: s.get('focus', {}).get('mine') is False)
            # Abrupt loss of the winning PTY must also release the lease.
            winner.process.close()
            other.until(lambda s: not s.get('focus') and len(s['members']) == 1)
            other.command('focus', acquire=True)
            other.until(lambda s: s.get('focus', {}).get('mine') is True)
            print('ok  concurrent same-name claims have one winner, PTY loss allows handoff')

    def writer(sid):
        before = list(writes)
        with start('agent', sid) as one, start('agent', sid) as two:
            a, b = Agent(one), Agent(two)
            for agent in (a, b):
                agent.until(lambda s: 'presence' in s and len(s['members']) == 2)
            leader, observer = [agent.state['presence']['member'] for agent in (a, b)]
            assert leader != observer
            call('writer', sid, '--member', str(leader))
            for agent in (a, b):
                agent.until(lambda s: s['presence'].get('writer', {}).get('member') == leader)
                assert agent.state['presence']['writer']['name'] == 'Ember'
                assert agent.state['frame']['writable'] == (agent is a)
            b.command('manage', id=sid, action=dict(kind='clear_writer'), denied=True)
            b.command('focus', acquire=True, denied=True)
            b.write('blocked', denied=True)
            a.write('assigned')
            a.until(lambda s: s['turn'] > b.state['turn'])
            assert a.state['presence']['member'] == leader
            assert a.state['presence']['writer']['member'] == leader
            call('writer', sid, '--member', str(observer))
            for agent in (a, b):
                agent.until(lambda s: s['presence']['writer']['member'] == observer)
            a.write('blocked', denied=True)
            b.write('next')
            wait(lambda: len(writes) == len(before) + 2)
            b.process.close()
            a.until(lambda s: s['presence']['paused'] and len(s['members']) == 1)
            assert 'writer' not in a.state['presence'] and not a.state['frame']['writable']
            a.write('blocked', denied=True)
            assert writes == before + [dict(kind='text', text=t, submit=False) for t in ('assigned', 'next')]
            call('resume', sid)
            a.until(lambda s: not s['presence']['paused'] and s['frame']['writable'])
            print('ok  agent IDs, writer-only input, combined receipts, transfer and paused disconnect')

    def limited(sid, role):
        before = list(writes)
        with start('mirror', sid) as mirror, start('agent', sid) as proc:
            mirror.expect_exact('只读')
            agent = Agent(proc)
            assert agent.state['role'] == role
            mirror.sendcontrol('t')
            mirror.send('forbidden\r')
            agent.command('focus', acquire=True, denied=True)
            agent.write('forbidden', denied=True)
            agent.command('propose', text='idea', turn=agent.state['turn'], denied=role == 'view')
            quit_mirror(mirror)
            state = call('snapshot', sid)
            assert not state.get('focus') and writes == before
            assert len(state['proposals']) == int(role == 'propose')
            print('ok ', role, 'cannot acquire focus or write')

    with ExitStack() as cleanup:
        broker = cleanup.enter_context(sp.Popen([*cli, 'serve', '--apps', 'frost', '--allow-input'],
                                               cwd=work, env=env, stdin=sp.DEVNULL))
        cleanup.callback(broker.terminate)
        path = work / 'jterm-remote-v1/frost.sock'
        wait(path.is_socket)
        peer = cleanup.enter_context(socket.socket(socket.AF_UNIX))
        peer.connect(str(path))
        pool = cleanup.enter_context(ThreadPoolExecutor(max_workers=1))
        worker = pool.submit(emulate, peer, pane, writes)
        cleanup.callback(worker.result, timeout=3)
        cleanup.callback(peer.shutdown, socket.SHUT_RDWR)
        wait(lambda: call('list')['panes'] == [pane])
        for role in ('edit', 'view', 'propose'):
            sid = call('share', pane['id'], '--role', role)['id']
            if role == 'edit':
                collaboration(sid)
                race(sid)
                gated(sid)
                writer(sid)
            else:
                limited(sid, role)
            call('stop', sid)
        assert not call('list')['sessions']


def lost_receipt(binary, root):
    """Cut the local link after a write but before its acknowledgement."""
    directory = root / 'jterm-remote-v1'
    directory.mkdir(mode=0o700, parents=True)
    env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=str(root), XDG_RUNTIME_DIR=str(root))
    pane = dict(app='frost', id='c' * 32, label='演示', pid=os.getpid(), number=1, writable=True)
    room = dict(id='b' * 32, pane=pane['id'], title='原会话', role='edit')
    writes, joins = [], []
    resumed = threading.Event()

    class Broker(socketserver.StreamRequestHandler):
        def handle(self):
            while header := self.rfile.read(4):
                packet = json.loads(self.rfile.read(int.from_bytes(header, 'big')))
                if packet['op'] == 'list':
                    reply = dict(status='catalog', panes=[pane], sessions=[room])
                elif packet['op'] == 'join':
                    joins.append(packet['id'])
                    frame = dict(rows=[[['原始内容', -1, -1, 0]]], cols=80, history=0,
                                 alternate=False, generation=1, writable=True,
                                 revision='0' * 16, clipped=False)
                    reply = dict(status='state', frame=frame, id=room['id'], role='edit',
                                 title=room['title'], turn=len(writes), members=['Ember'], proposals=[])
                elif packet['op'] == 'poll':
                    reply = dict(status='unchanged')
                else:
                    assert packet['op'] == 'write', packet
                    writes.append(packet['input'])
                    if len(writes) == 1:
                        return
                    resumed.set()
                    reply = dict(status='ok')
                data = json.dumps(reply).encode()
                self.wfile.write(len(data).to_bytes(4, 'big') + data)

    with ExitStack() as stack:
        broker = stack.enter_context(socketserver.ThreadingUnixStreamServer(
            str(directory / 'frost.sessions'), Broker))
        threading.Thread(target=broker.serve_forever, daemon=True).start()
        stack.callback(broker.shutdown)
        with pexpect.spawn(str(binary), ['terminal', 'session', 'mirror', 'Frost', '--name', 'Ember'],
                           cwd=str(root), env=env, encoding='utf-8', timeout=6) as child:
            child.expect_exact('直接输入')
            child.send('only-once\r\x1b[A\r')
            child.expect_exact('已重连')
            child.expect_exact('上次操作未确认')
            child.send('ignored\r')
            child.sendcontrol('g')
            child.expect_exact('直接输入')
            child.send('resumed')
            assert resumed.wait(4)
            child.sendcontrol('q')
            child.expect(pexpect.EOF)
    assert joins == [room['id'], room['id']]
    assert writes == [dict(kind='text', text='only-once', submit=True),
                      dict(kind='text', text='resumed', submit=False)], writes
    print('ok  dropped write acknowledgement, pinned ID, no duplicated or queued bytes')


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path,
                        default=Path(__file__).resolve().parents[1] / 'target/debug/jwm-remote')
    parser.add_argument('--expiry', action='store_true')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires assertions')
    with tempfile.TemporaryDirectory(prefix='jts-focus-', dir='/tmp') as tmp:
        run(args.jwm_remote.resolve(), Path(tmp), args.expiry)
        lost_receipt(args.jwm_remote.resolve(), Path(tmp) / 'loss')
