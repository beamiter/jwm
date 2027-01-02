#!/usr/bin/env python3
"""Exercise the owner picker, JWM lock and pane lifetime on private Unix sockets.

Requires Linux and Python pexpect. Pass --expiry for a real one-minute timeout.
No real terminal apps, display, login service or network are used.
"""
import argparse
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import socket
import socketserver
import subprocess as sp
import tempfile
import threading
import time

import pexpect


class Lock(socketserver.StreamRequestHandler):
    def handle(self):
        for line in self.rfile:
            assert json.loads(line) == {'query': 'get_system_ui'}
            if self.server.delay:
                time.sleep(self.server.delay)
            locked = self.server.locked.is_set()
            ui = dict(active=locked, kind='lock_screen' if locked else None)
            self.wfile.write(json.dumps(dict(success=True, data=ui)).encode() + b'\n')


def wait(check):
    deadline = time.monotonic() + 6
    while not check():
        assert time.monotonic() < deadline, 'fixture failed to reach expected state'
        time.sleep(.04)


def run(binary, work, expiry, legacy=None):
    env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=str(work), XDG_RUNTIME_DIR=str(work))
    cli = [str(binary), 'terminal', 'session']
    pane = dict(app='forge', id='c' * 32, label='演示', pid=os.getpid(), number=4, writable=True)
    other = dict(pane, id='d' * 32, number=5)
    panes = [pane]
    writes = []
    busy = threading.Event()
    stall = threading.Event()
    generation = 1

    def request(*args, denied=False):
        result = sp.run([*cli, *args, '--json'], cwd=work, env=env, stdin=sp.DEVNULL,
                        capture_output=True, text=True, timeout=6)
        if denied:
            assert result.returncode == 1 and 'Usage:' not in result.stderr, result
            return
        assert result.returncode == 0, result.stderr
        return json.loads(result.stdout)

    def serve_pane(peer):
        with peer.makefile('rb') as reader:
            while header := reader.read(4):
                packet = json.loads(reader.read(int.from_bytes(header, 'big')))
                if packet['op'] == 'list':
                    reply = dict(status='catalog', panes=panes)
                elif packet['op'] == 'read' and not packet['pane']:
                    reply = dict(status='workspace', panes=panes, windows=[], tabs=[])
                elif packet['op'] == 'read' and packet['pane'] in {p['id'] for p in panes}:
                    revision = f'{generation:016x}'
                    text = '预览内容' if packet['pane'] == pane['id'] else '第二窗格'
                    frame = dict(rows=[[[text, -1, -1, 0]]], cols=40, history=0,
                                 alternate=False, generation=generation, writable=True,
                                 revision=revision, clipped=False, history_cursor="older")
                    reply = (dict(status='unchanged') if packet['known'] == revision
                             else dict(status='frame', frame=frame))
                    if busy.is_set() or stall.is_set():
                        busy.clear()
                        reply = dict(status='busy')
                elif packet['op'] == 'history':
                    assert packet['cursor'] == 'older'
                    reply = dict(status='history', cols=40, cursor='', clipped=False,
                                 rows=[[['更早', 1, -1, 0], ['的预览内容', 2, -1, 0]]])
                else:
                    writes.append(packet)
                    reply = dict(status='accepted')
                data = json.dumps(reply).encode()
                peer.sendall(len(data).to_bytes(4, 'big') + data)

    @contextmanager
    def attached():
        with socket.socket(socket.AF_UNIX) as peer:
            path = work / 'jterm-remote-v1/forge.sock'
            wait(path.is_socket)
            peer.connect(str(path))
            worker = threading.Thread(target=serve_pane, args=(peer,), daemon=True)
            worker.start()
            try:
                wait(lambda: request('list')['panes'] == [pane])
                yield
            finally:
                peer.shutdown(socket.SHUT_RDWR)
                worker.join(timeout=3)
                assert not worker.is_alive()

    def picker(*steps, denied=False):
        with pexpect.spawn(cli[0], cli[1:], cwd=str(work), env=env, encoding='utf-8', timeout=6) as child:
            for prompt, answer in [('五终端', None), ('forge', None), ('输入编号', '1'), *steps]:
                child.expect_exact(prompt)
                if answer is not None:
                    child.sendline(answer)
            child.expect(pexpect.EOF)
            child.close()
            assert child.exitstatus == int(denied), child.before

    def share():
        return request('share', pane['id'], '--role', 'edit', '--minutes', '1')['id']

    def refused(sid):
        request('send', sid, 'blocked', '--turn', '0', denied=True)
        assert not request('list')['sessions'] and not writes

    def interactive(*args):
        return pexpect.spawn(cli[0], cli[1:] + list(args), cwd=str(work), env=env,
                             encoding='utf-8', timeout=6)

    def owner_controls():
        sid = share()
        with interactive('mirror', sid) as child, interactive('manage', pane['id']) as menu:
            child.expect_exact('直接输入')
            child.sendcontrol('t')
            child.expect_exact('专注输入')
            menu.expect_exact('暂停共享输入')
            menu.sendline('p')
            menu.expect_exact('输入已暂停')
            child.expect_exact('输入已暂停')
            status = request('pause', 'forge')
            assert status['input_paused'] and status['focus'] is None
            assert status['members'] == ['mirror']
            assert 'frame' not in status and '预览内容' not in str(status)
            state = request('snapshot', sid)
            assert not state['frame']['writable'] and state['turn'] == 1
            request('send', sid, 'blocked', '--turn', '1', denied=True)
            request('chord', sid, 'left', '--shift', '--turn', '1', denied=True)
            child.send('blocked\r\x14')
            request('propose', sid, '暂停时仍可提议')
            child.sendcontrol('g')
            child.expect_exact('暂停时仍可提议')
            child.send('草稿')
            child.expect_exact('草稿')
            child.sendcontrol('f')
            child.expect_exact('搜索')
            child.send('预览')
            child.expect_exact('1/1 行')
            child.send('\x1b[5~')
            child.expect_exact('2/2 行')
            child.expect_exact('更早的预览内容')
            child.send('\r')
            child.expect_exact('1/2 行')
            child.send('\x06discarded-on-exit\r')
            child.expect_exact('草稿')
            child.sendcontrol('g')
            child.expect_exact('输入已暂停')
            menu.sendline('+')
            menu.expect_exact('增加几分钟')
            menu.sendline('20')
            menu.expect_exact('剩余 21 分钟')
            request('extend', sid, '--minutes', '1440', denied=True)
            result = request('extend', sid[:8], '--minutes', '10')
            assert 1800 < result['remaining_seconds'] <= 1860 and result['input_paused']
            menu.sendline('u')
            menu.expect_exact('输入 edit')
            menu.sendline('no')
            menu.expect_exact('输入已暂停')
            assert request('status')['input_paused']
            menu.sendline('u')
            menu.expect_exact('输入 edit')
            menu.sendline('edit')
            child.expect_exact('输入已恢复')
            assert request('resume')['input_paused'] is False
            child.send('discarded\r\x07also-discarded\r')
            child.expect_exact('直接输入')
            state = request('snapshot', sid)
            assert len(state['proposals']) == 1 and not state.get('focus')
            assert state['turn'] == 2 and state['frame']['writable']
            request('send', sid, 'stale', '--turn', '0', denied=True)
            # This pane did not advertise chords. Never downgrade to a plain key.
            child.send('\x1b[1;2D\r')
            child.expect_exact('源窗格不支持此组合键')
            assert not writes
            child.sendcontrol('q')
            menu.sendline('')
            child.expect(pexpect.EOF)
            menu.expect(pexpect.EOF)
        request('stop', sid)
        request('extend', sid, '--minutes', '10', denied=True)
        for role in ('view', 'propose'):
            sid = request('share', pane['id'], '--role', role)['id']
            for op in ('pause', 'resume'):
                request(op, sid, denied=True)
            assert not request('snapshot', sid)['frame']['writable']
            request('stop', sid)
        assert not writes
        print('ok  menu and CLI pause/resume, stale turns, bounded extension, local search and legacy pane')

    def admission_controls():
        # Two identically named editors share one sealed room. Only the
        # selected connection number can be removed.
        sid = share()
        with interactive('mirror', sid, '--name', 'Ember') as first:
            first.expect_exact('直接输入')
            first.sendcontrol('t')
            first.expect_exact('专注输入')
            with interactive('mirror', sid, '--name', 'Ember') as second:
                second.expect_exact('Ember 专注中')
                info = request('status', sid)
                access = info['admission']
                a, b = access['connections']
                assert not access['sealed'] and a['member'] < b['member']
                assert a['focused'] and not b['focused']
                assert a['name'] == b['name'] == 'Ember'
                assert a['role'] == b['role'] == 'edit'
                assert '预览内容' not in str(info)
                request('remove', sid, '--member', str(a['member']), denied=True)
                with interactive('manage', pane['id']) as menu:
                    menu.expect_exact('成员管理')
                    menu.sendline('g')
                    menu.expect_exact('暂时从共享池隐藏')
                    menu.sendline('l')
                    menu.expect_exact('已拒绝新连接和重连')
                    assert request('seal', sid)['admission']['sealed']
                    assert not request('probe', '--local')['sessions']
                    request('snapshot', sid, denied=True)
                    request('open', sid, '--to', 'ember', denied=True)
                    report = sp.check_output([*cli, 'extend', sid, '--minutes', '1'],
                                             cwd=work, env=env, text=True, timeout=6)
                    assert 'session unseal' in report and 'session open' not in report
                    request('remove', sid[:8], '--member', str(a['member']), denied=True)
                    menu.sendline('1')
                    menu.expect_exact(f"移除连接 #{a['member']}")
                    menu.sendline('no')
                    menu.expect_exact('已拒绝新连接和重连')
                    assert len(request('status', sid)['members']) == 2
                    menu.sendline('1')
                    menu.expect_exact('输入 remove')
                    menu.sendline('remove')
                    first.expect(pexpect.EOF)
                    second.expect_exact('直接输入')
                    info = request('status', sid)
                    assert info['focus'] is None and info['admission']['connections'] == [b]
                    request('remove', sid, '--member', str(a['member']), denied=True)
                    menu.expect_exact('已拒绝新连接和重连')
                    menu.sendline('u')
                    menu.expect_exact('输入 open')
                    menu.sendline('open')
                    menu.expect_exact('暂时从共享池隐藏')
                    menu.sendline('')
                    menu.expect_exact('结束共享')
                    menu.sendline('')
                    menu.expect(pexpect.EOF)
                assert request('probe', '--local')['sessions'][0]['id'] == sid
                # A disconnected member cannot use an old connection for
                # a combined write while waiting for the client's next poll.
                with socket.socket(socket.AF_UNIX) as link:
                    link.settimeout(4)
                    link.connect(str(work / 'jterm-remote-v1/forge.sessions'))
                    with link.makefile('rb') as reader:
                        def exchange(op, **fields):
                            data = json.dumps(dict(op=op, **fields)).encode()
                            link.sendall(len(data).to_bytes(4, 'big') + data)
                            return json.loads(reader.read(int.from_bytes(reader.read(4), 'big')))
                        joined = exchange('join', id=sid, role='edit', name='Ember')
                        assert joined['frame']['writable']
                        assert exchange('control', id=sid, action=dict(kind='seal', sealed=True))['status'] == 'error'
                        info = request('seal', sid)
                        c = info['admission']['connections'][-1]
                        assert c['member'] > b['member']
                        info = request('remove', sid, '--member', str(c['member']))
                        assert info['admission']['connections'] == [b]
                        assert exchange('write_sync', turn=0, generation=1, alternate=False,
                                        base=joined['frame']['revision'], input=dict(kind='key', key='enter'))['status'] == 'error'
                        assert exchange('history', cursor='older')['status'] == 'error'
                        assert exchange('poll', known='')['status'] == 'error'
                assert not request('unseal', sid)['admission']['sealed']
                assert request('snapshot', sid)['turn'] == 0
                second.sendcontrol('q')
                second.expect(pexpect.EOF)
        assert not writes
        request('stop', sid)
        print('ok  seal, hidden directory, duplicate names, stable removal, focus release and unseal')

    def writer_controls():
        sid = share()

        def assign(member, **kwargs):
            return request('writer', sid, '--member', str(member), **kwargs)

        with interactive('mirror', sid, '--name', 'Ember') as first:
            first.expect_exact('直接输入')
            first.sendcontrol('t')
            first.expect_exact('专注输入')
            with interactive('mirror', sid, '--name', 'Ember') as second:
                second.expect_exact('Ember 专注中')
                a, b = [m['member'] for m in request('status', sid)['admission']['connections']]
                first.sendcontrol('o')
                first.expect_exact(f'我的连接 #{a}')
                first.sendcontrol('o')
                first.expect_exact('专注输入')
                request('writer', sid[:8], '--member', str(b), denied=True)
                assign(99, denied=True)
                with interactive('manage', pane['id']) as menu:
                    menu.expect_exact('成员管理')
                    menu.sendline('g')
                    menu.expect_exact('仅此编辑者可输入')
                    menu.sendline('w')
                    menu.expect_exact('选择一位在线编辑者')
                    menu.sendline('2')
                    menu.expect_exact(f'指定主笔 #{b}')
                    menu.sendline('no')
                    menu.expect_exact('选择一位在线编辑者')
                    assert 'writer' not in request('status', sid)['admission']
                    menu.sendline('2')
                    menu.expect_exact('输入 writer')
                    menu.sendline('writer')
                    menu.expect_exact('取消指定主笔')
                    first.expect_exact(f'主笔 #{b}')
                    second.expect_exact('主笔 · 直接输入')
                    info = assign(b)
                    assert info['admission']['writer'] == b and not info['focus']
                    snapshot = request('snapshot', sid)
                    assert snapshot['turn'] == 1 and not snapshot['frame']['writable']
                    request('send', sid, 'blocked', '--turn', '1', denied=True)
                    first.send('blocked\r\x14')
                    request('propose', sid, 'review only')
                    second.send('ok')
                    wait(lambda: len(writes) == 1)
                    assert writes.pop()['input']['text'] == 'ok'
                    menu.sendline('a')
                    menu.expect_exact('输入 edit')
                    menu.sendline('edit')
                    first.expect_exact('输入已恢复')
                    first.send('blocked\r')
                    first.sendcontrol('g')
                    first.expect_exact('直接输入')
                    menu.sendline('')
                    menu.expect_exact('结束共享')
                    menu.sendline('')
                    menu.expect(pexpect.EOF)
                assert not writes
                assert request('pause', sid)['input_paused']
                info = assign(a)
                assert info['input_paused'] and info['admission']['writer'] == a
                assert request('writer', sid, '--clear')['input_paused']
                assert assign(b)['input_paused']
                assert request('resume', sid)['admission']['writer'] == b
                second.sendcontrol('q')
                second.expect(pexpect.EOF)
                wait(lambda: request('status', sid)['input_paused'])
                assert 'writer' not in request('status', sid)['admission']
                assert not request('snapshot', sid)['frame']['writable']
                assign(b, denied=True)
                request('resume', sid)
                assert request('snapshot', sid)['frame']['writable']
                assign(a)
                request('seal', sid)
                after = request('remove', sid, '--member', str(a))
                assert after['input_paused'] and after['admission']['sealed']
                assert not after['admission']['connections'] and 'writer' not in after['admission']
                first.expect(pexpect.EOF)
        assert not writes
        request('stop', sid)
        print('ok  named writer, focus retirement, rejected input, explicit clear, detach and removal pause input')

    def writer_protocol():
        sid = share()
        with ExitStack() as stack:
            def connect(role):
                link = stack.enter_context(socket.socket(socket.AF_UNIX))
                link.settimeout(4)
                link.connect(str(work / 'jterm-remote-v1/forge.sessions'))
                reader = stack.enter_context(link.makefile('rb'))

                def exchange(op, **fields):
                    data = json.dumps(dict(op=op, **fields)).encode()
                    link.sendall(len(data).to_bytes(4, 'big') + data)
                    return json.loads(reader.read(int.from_bytes(reader.read(4), 'big')))
                state = exchange('join', id=sid, role=role, name='same')
                assert state['role'] == role
                return exchange, state['frame']['revision']

            editor, rev = connect('edit')
            other, _ = connect('edit')
            viewer, _ = connect('view')
            guest, _ = connect('propose')
            a, b, c, d = [m['member'] for m in request('status', sid)['admission']['connections']]
            for member in [c, d]:
                request('writer', sid, '--member', str(member), denied=True)
            assert editor('manage', id=sid, action=dict(kind='assign', member=a))['status'] == 'error'
            old = editor('poll', known='jterm-sync-v2:' + rev)
            assert old['status'] == 'update' and 'presence' not in old
            assert guest('poll', known='jterm-sync-v3:' + rev)['presence']['member'] == d
            assert viewer('poll', known='jterm-sync-v3:' + rev)['presence']['member'] == c
            request('writer', sid, '--member', str(b))
            assert guest('poll', known='jterm-sync-v3:' + rev)['presence']['writer']['member'] == b
            assert guest('propose', text='idea', turn=1)['status'] == 'ok'
            assert editor('focus', acquire=True)['status'] == 'error'
            assert editor('write_sync', turn=1, generation=1, alternate=False, base=rev,
                          input=dict(kind='key', key='enter'))['status'] == 'error'
            request('writer', sid, '--member', str(a))
            blocked = editor('poll', known='jterm-sync-v1:' + rev)
            assert not blocked['frame']['writable'] and 'presence' not in blocked
            assert editor('focus', acquire=True)['status'] == 'error'
            restored = editor('poll', known='jterm-sync-v1:' + rev)
            assert restored['frame']['writable'] and restored['turn'] == 2
            assert not other('poll', known=rev)['frame']['writable']
            assert other('write', turn=2, generation=1, alternate=False,
                         input=dict(kind='key', key='enter'))['status'] == 'error'
            assert not writes
        request('stop', sid)
        print('ok  restricted roles, no stale write or focus after rapid handoff, v2 state unchanged')

    def rapid_resume():
        # A participant may be rendering a local page when the owner pauses
        # and resumes. Do not rely on any client-side polling delay here.
        sid = share()
        with socket.socket(socket.AF_UNIX) as link:
            link.settimeout(4)
            link.connect(str(work / 'jterm-remote-v1/forge.sessions'))
            with link.makefile('rb') as reader:
                def exchange(op, **fields):
                    data = json.dumps(dict(op=op, **fields)).encode()
                    link.sendall(len(data).to_bytes(4, 'big') + data)
                    return json.loads(reader.read(int.from_bytes(reader.read(4), 'big')))

                first = exchange('join', id=sid, role='edit', name='slow-reader')
                known = first['frame']['revision']
                assert first['frame']['writable']
                assert exchange('control', id=sid, action=dict(kind='pause'))['status'] == 'error'
                assert request('pause', sid)['input_paused']
                assert not request('resume', sid)['input_paused']
                paused = exchange('poll', known=known)
                assert paused['turn'] == 2 and not paused['frame']['writable']
                assert exchange('write', turn=2, generation=1, alternate=False,
                                input=dict(kind='key', key='enter'))['status'] == 'error'
                assert exchange('poll', known=known)['frame']['writable']
                assert exchange('poll', known=known)['status'] == 'unchanged'
        assert not writes
        request('stop', sid)
        print('ok  a complete pause between polls cannot silently reinstate a displayed grant')

    def mixed_versions():
        old = [str(legacy), 'terminal', 'session']
        sid = share()
        with pexpect.spawn(old[0], old[1:] + ['mirror', sid], cwd=str(work),
                           env=env, encoding='utf-8', timeout=6) as child:
            child.expect_exact('直接输入')
            request('pause', sid)
            child.expect_exact('只读')
            child.send('blocked\r')
            child.expect_exact('提案与回看')
            status = json.loads(sp.check_output([*old, 'status', sid, '--json'], cwd=work, env=env))
            assert status['id'] == sid and 'input_paused' not in status
            request('resume', sid)
            child.expect_exact('直接输入')
            child.sendcontrol('q')
            child.expect(pexpect.EOF)
        assert not writes
        request('stop', sid)
        print('ok  previous client status and mirror follow a current broker without schema errors')

    def sleeping_display():
        # A sleeping compositor may take a second for every lock check.
        # Connect while the monitor is already asleep. Every
        # client must stay connected, discard buffered input and see recovery.
        sid = share()
        with ExitStack() as stack:
            viewers = []
            wm.delay = 1.0
            for name in ('Anvil', 'Ember', 'Frost', 'Aether'):
                child = stack.enter_context(interactive('mirror', sid, '--name', name))
                viewers.append(child)
            for child in viewers:
                child.expect_exact('直接输入')
            assert len(request('status')['members']) == 4
            stall.set()
            for child in viewers:
                child.expect_exact('正在自动刷新', timeout=8)
                child.send('during-stall\r')
            time.sleep(2.5)
            wm.delay = 0
            stall.clear()
            for child in viewers:
                child.expect_exact('画面已恢复', timeout=8)
                assert '正在重连' not in child.before
                child.send('before-confirm\r\x07after-confirm\r')
                child.expect_exact('直接输入')
            assert len(request('status')['members']) == 4 and not writes
            wm.locked.set()
            for child in viewers:
                child.expect(pexpect.EOF)
            assert not request('list')['sessions'] and not writes
            wm.locked.clear()
        print('ok  four overlapping slow lock checks, stalled source, explicit resume and lock revocation')

    def mirrors():
        with interactive('mirror') as child:
            child.expect_exact('i 用邀请文件连接')
            child.sendline('')
            child.expect(pexpect.EOF)
        panes.append(other)
        wait(lambda: len(request('list')['panes']) == 2)
        busy.set()
        with interactive('manage', other['id']) as child:
            child.expect_exact('第二窗格')
            assert not busy.is_set()
            child.expect_exact('选择权限')
            child.send('\x1b[B\x1b[B')
            child.expect_exact('› 2')
            child.send('\r')
            child.expect_exact('会话名')
            child.sendline('思路讨论')
            child.expect_exact('补齐 4 个终端')
            child.expect_exact('结束共享')
            child.sendline('r')
            child.expect_exact('结束共享')
            child.sendline('')
            child.expect(pexpect.EOF)
        room, = request('list')['sessions']
        assert room['pane'] == other['id'] and room['role'] == 'propose'
        with interactive('manage', other['id']) as child:
            child.expect_exact('结束共享')
            child.send('em')
            with interactive('mirror', room['id'], '--name', 'Ember') as joining:
                joining.expect_exact('只读')
                child.expect_exact('补齐 3 个终端')
                child.expect_exact('● 在线')
                child.expect_exact('em')
                joining.sendcontrol('q')
                joining.expect(pexpect.EOF)
            child.expect_exact('补齐 4 个终端')
            assert request('status')['members'] == []
            child.send('\x1b[A')
            child.expect_exact('› 3')
            child.send('\x1b')
            child.expect(pexpect.EOF)
        assert request('list')['sessions'] == [room]
        print('ok  automatic presence, typed filter retained, arrow selection, escape, no accidental stop')
        busy.set()
        sid = share()
        assert not busy.is_set()
        request('status', denied=True)
        request('open', denied=True)
        result = sp.run([*cli, 'open', 'Forge', '--to', 'all'], env=env, cwd=work,
                        capture_output=True, timeout=5, text=True)
        assert result.returncode and '多个匹配' in result.stderr, result
        with interactive('mirror', 'Forge') as child:
            child.expect_exact('选择镜像来源')
            child.expect_exact('输入编号')
            option, = [line.split()[0] for line in child.before.splitlines() if '思路讨论' in line]
            child.sendline(option)
            child.expect_exact('只读')
            child.expect_exact('第二窗格')
            child.send('typed directly\r')
            child.sendcontrol('g')
            child.expect_exact('返回镜像')
            child.send('建议\r')
            child.expect_exact('提议已发布')
            child.sendcontrol('g')
            child.expect_exact('只读')
            child.sendcontrol('q')
            child.expect(pexpect.EOF)
        proposal, = request('snapshot', room['id'])['proposals']
        assert proposal['text'] == '建议' and not request('snapshot', sid)['proposals']
        with interactive('manage', other['id']) as child:
            child.expect_exact('结束共享')
            child.sendline('3')
            child.expect_exact('输入 stop')
            child.sendline('stop')
            child.expect(pexpect.EOF)
        busy.set()
        with interactive('mirror', sid[:12]) as child:
            child.expect_exact('直接输入')
            assert not busy.is_set()
            status = request('status')
            assert status['id'] == sid and status['members'] == ['mirror']
            assert 0 < status['remaining_seconds'] <= 60
            assert 'frame' not in status and '预览内容' not in str(status)
            child.sendcontrol('o')
            child.expect_exact('会话信息')
            child.send('never send\r\t')
            child.expect_exact('本地只看已开启')
            child.send('\x0fdiscard-on-exit\r')
            child.expect_exact('本地只看')
            child.send('no-input\r')
            child.expect_exact('按键未发送')
            child.sendcontrol('g')
            child.expect_exact('返回镜像')
            child.send('\x05\x05safe proposal\r')
            child.expect_exact('提议已发布')
            assert request('status', 'forge')['proposal_count'] == 1
            child.sendcontrol('o')
            child.expect_exact('会话信息')
            child.send('\t')
            child.expect_exact('Tab 开启本地只看')
            child.sendcontrol('o')
            child.expect_exact('返回镜像')
            child.sendcontrol('g')
            child.expect_exact('直接输入')
            assert not writes
            print('ok  live status, local info, input protection, proposal-only draft and return')
            child.send('\x1b[200~a\rb\x1b[201~\r')
            child.expect_exact('粘贴未发送')
            request('stop', sid)
            child.expect(pexpect.EOF)
        assert not writes and not request('list')['sessions']
        panes.remove(other)
        wait(lambda: request('list')['panes'] == [pane])
        print('ok  exact tab, two-share selection, role, proposal, busy join, rejected paste and live revocation')

    with ExitStack() as cleanup:
        wm = cleanup.enter_context(socketserver.ThreadingUnixStreamServer(str(work / 'jwm-ipc.sock'), Lock))
        wm.locked = threading.Event()
        wm.delay = 0
        threading.Thread(target=wm.serve_forever, daemon=True).start()
        cleanup.callback(wm.shutdown)
        broker = cleanup.enter_context(sp.Popen([*cli, 'serve', '--apps', 'forge', '--allow-input'],
                                               env=env, cwd=work, stdin=sp.DEVNULL))
        cleanup.callback(broker.terminate)
        with attached():
            edit = [('预览内容', None), ('选择权限', '3')]
            picker(*edit, ('请输入 edit', 'no'))
            assert not request('list')['sessions']
            picker(*edit, ('请输入 edit', 'edit'), ('会话名', '协作'), ('已共享 协作', None))
            session, = request('list')['sessions']
            assert session['role'] == 'edit' and session['pane'] == pane['id']
            assert request('snapshot', session['id'])['frame']['writable']
            picker(('结束共享', '3'), ('输入 stop', 'no'), ('输入编号', 'q'))
            assert request('list')['sessions'] == [session]
            picker(('结束共享', '3'), ('输入 stop', 'stop'))
            refused(session['id'])
            print('ok  picker preview, edit confirmation, stop cancellation and confirmed stop')
            mirrors()
            owner_controls()
            rapid_resume()
            admission_controls()
            writer_controls()
            writer_protocol()
            if legacy:
                mixed_versions()
            sleeping_display()

            sid = share()
            wm.locked.set()
            request('status', sid, denied=True)
            refused(sid)
            picker(('unlock the desktop', None), denied=True)
            request('share', pane['id'], denied=True)
            wm.locked.clear()
            refused(sid)
            print('ok  lock denies preview, new share and existing input, no grant survives unlock')

            sid = share()
            generation += 1
            refused(sid)
            retired = share()
        wait(lambda: not request('list')['panes'])
        with attached():
            refused(retired)
            print('ok  changed generation and replacement owner cannot inherit the share')
            if expiry:
                start = time.monotonic()
                sid = share()
                with sp.Popen([*cli, 'watch', sid], env=env, cwd=work, stdout=sp.DEVNULL) as watcher:
                    try:
                        watcher.wait(timeout=65)
                    finally:
                        watcher.terminate()
                assert time.monotonic() - start >= 59.9
                refused(sid)
                print('ok  one-minute expiration disconnects a live watcher and refuses new input')

    if legacy:
        # Keep the older service separate from the stopped mock JWM and
        # its socket. An unreachable lock service must fail closed.
        work = work / 'previous'
        work.mkdir(mode=0o700)
        env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work))
        with ExitStack() as cleanup:
            old = [str(legacy), 'terminal', 'session']
            broker = cleanup.enter_context(sp.Popen([*old, 'serve', '--apps', 'forge', '--allow-input'],
                                                   env=env, cwd=work, stdin=sp.DEVNULL))
            cleanup.callback(broker.terminate)
            with attached():
                sid = share()
                assert 'input_paused' not in request('status', sid)
                request('pause', sid, denied=True)
                request('extend', sid, '--minutes', '5', denied=True)
                with interactive('mirror', sid) as child:
                    child.expect_exact('直接输入')
                    child.sendcontrol('f')
                    child.expect_exact('搜索')
                    child.send('预览')
                    child.expect_exact('1/1 行')
                    child.sendcontrol('q')
                    child.expect(pexpect.EOF)
                request('stop', sid)
                assert not writes
                print('ok  current client on previous broker retains local search and refuses unavailable management')


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path,
                        default=Path(__file__).resolve().parents[1] / 'target/debug/jwm-remote')
    parser.add_argument('--expiry', action='store_true')
    parser.add_argument('--legacy-binary', type=Path, help='previous broker supporting session status')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires assertions')
    with tempfile.TemporaryDirectory(prefix='jts-owner-', dir='/tmp') as tmp:
        run(args.jwm_remote.resolve(), Path(tmp), args.expiry,
            args.legacy_binary.resolve() if args.legacy_binary else None)
