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


def run(binary, work, expiry):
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
                                 revision=revision, clipped=False)
                    reply = (dict(status='unchanged') if packet['known'] == revision
                             else dict(status='frame', frame=frame))
                    if busy.is_set() or stall.is_set():
                        busy.clear()
                        reply = dict(status='busy')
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


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path,
                        default=Path(__file__).resolve().parents[1] / 'target/debug/jwm-remote')
    parser.add_argument('--expiry', action='store_true')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires assertions')
    with tempfile.TemporaryDirectory(prefix='jts-owner-', dir='/tmp') as tmp:
        run(args.jwm_remote.resolve(), Path(tmp), args.expiry)
