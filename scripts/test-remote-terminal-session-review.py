#!/usr/bin/env python3
"""Exercise local review, proposals and input boundaries on a private mirror.

Requires Linux and pexpect. The synthetic Frost pane only records writes, with
no access to desktop applications, real shared sessions or network services.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import socket
import subprocess as sp
import tempfile
import time

import pexpect


UP, DOWN, RIGHT, LEFT = ('\x1b[' + key for key in 'ABCD')
HOME, END, PGUP, PGDN = ('\x1b[' + key for key in ('H', 'F', '5~', '6~'))
REVIEW, SEARCH, BOARD, INFO, PROPOSALS, COPY = '\x02', '\x06', '\x07', '\x0f', '\x10', '\x19'
REPLAY = '\x0e'
DISCARD = 'must-not-write\r'
SIZE = (14, 100)


def wait(check):
    deadline = time.monotonic() + 6
    while not check():
        assert time.monotonic() < deadline, 'private pane did not reach expected state'
        time.sleep(.025)


class Screen:
    """Reconstruct the viewer's changed rows, including header-only repaints."""

    def __init__(self, child):
        self.child = child
        self.lines = [''] * SIZE[0]

    def read(self):
        chunks = []
        while True:
            try:
                chunks.append(self.child.read_nonblocking(65536, timeout=.02 if chunks else .1))
            except pexpect.TIMEOUT:
                break
        data = ''.join(chunks)
        if '\x1b[2J' in data:
            self.lines = [''] * SIZE[0]
            data = data.rsplit('\x1b[2J', 1)[1]
        parts = re.split(r'\x1b\[(\d+);1H\x1b\[2K', data)
        for pos, line in zip(parts[1::2], parts[2::2]):
            self.lines[int(pos) - 1] = re.sub(r'\x1b\[[0-9;]*m', '', line).rstrip()

    def see(self, *markers, keys='', until=lambda text: True):
        if keys:
            self.child.send(keys)
        deadline = time.monotonic() + 6
        while True:
            self.read()
            text = '\n'.join(self.lines)
            if all(marker in text for marker in markers) and until(text):
                return text
            assert time.monotonic() < deadline, (keys, markers, text)

    def numbers(self):
        return [int(n) for n in re.findall(r'row-(\d+)', '\n'.join(self.lines))]


class Source:
    pane = dict(app='frost', id='c' * 32, label='演示', pid=os.getpid(), number=1, writable=True)

    def __init__(self):
        self.version = 0
        self.writes = []
        self.history = []

    @staticmethod
    def rows(start, stop):
        return [[[f'row-{i:03} ', 3, -1, 1], ['x' * 94 + 'EDGE', -1, -1, 0]]
                for i in range(start, stop)]

    def serve(self, peer):
        with peer.makefile('rb') as reader:
            while header := reader.read(4):
                req = json.loads(reader.read(int.from_bytes(header, 'big')))
                if req['op'] == 'list':
                    reply = dict(status='catalog', panes=[self.pane])
                elif req['op'] == 'read' and not req['pane']:
                    reply = dict(status='workspace', panes=[self.pane], windows=[], tabs=[])
                elif req['op'] == 'read':
                    assert req['pane'] == self.pane['id']
                    version = self.version
                    revision = f'{version:016x}'
                    start = 100 + 100 * version
                    frame = dict(rows=self.rows(start, start + 48), cols=120, history=16,
                                 generation=1, writable=True, alternate=False, clipped=False,
                                 revision=revision, history_cursor='older')
                    if version == 2:
                        frame.update(alternate=True, history=0, history_cursor='')
                        frame['rows'][3] = [['宽' * 52 + 'FL', 5, -1, 0],
                                            ['ASH 结果', 4, -1, 1]]
                    if version in (3, 4):
                        frame['rows'][25 - version] = [['持续输出', version, -1, 0]]
                    reply = (dict(status='unchanged') if req['known'] == revision
                             else dict(status='frame', frame=frame))
                elif req['op'] == 'history':
                    assert req['cursor'] == 'older'
                    self.history.append(req['cursor'])
                    reply = dict(status='history', cols=120, rows=self.rows(76, 100),
                                 cursor='', clipped=False)
                else:
                    assert req['op'] == 'write' and req['pane'] == self.pane['id']
                    self.writes.append(req['input'])
                    reply = dict(status='accepted')
                data = json.dumps(reply).encode()
                peer.sendall(len(data).to_bytes(4, 'big') + data)


def review(screen, source):
    screen.see('直接输入', 'row-147')
    screen.see('回看', 'row-147', keys=REVIEW)
    frozen = screen.numbers()
    assert frozen == list(range(frozen[0], 148))
    source.version += 1
    screen.see('新输出')
    assert screen.numbers() == frozen
    screen.see('回看', keys=UP, until=lambda _: screen.numbers() and screen.numbers()[-1] == 146)
    screen.see('回看', keys=DOWN, until=lambda _: screen.numbers() == frozen)
    screen.see('回看', keys=PGUP, until=lambda _: screen.numbers() and screen.numbers()[-1] < 146)
    screen.see('回看', keys=PGDN, until=lambda _: screen.numbers() == frozen)
    screen.see('row-100', keys=HOME)
    screen.see('EDGE', keys=RIGHT)
    screen.see('row-100', keys=LEFT, until=lambda text: 'EDGE' not in text)
    screen.see('回看', keys=PGUP, until=lambda _: screen.numbers() and screen.numbers()[0] < 100)
    assert source.history == ['older']
    screen.see('搜索', keys=SEARCH)
    screen.see('row-077', '1/1', keys='row-077')
    screen.see('回看', keys='\x1b')
    screen.see('直接输入', 'row-247', keys=END + DISCARD)
    screen.see('回看', keys=REVIEW)
    screen.see('直接输入', keys='\x1b')
    screen.see('回看', keys=REVIEW)
    screen.see('直接输入', keys=REVIEW + DISCARD)
    assert not source.writes, source.writes
    print('ok  frozen log, new output, line/page navigation, edges, older history, search and exits')


def quotation(screen, source, call, sid):
    screen.see('搜索', '无匹配', keys=SEARCH + 'ROW-246')
    screen.see('1/1 行', 'row-246', keys='\t')
    screen.see('已引用到草稿', '返回镜像', keys=COPY + DISCARD)
    assert 'EDGE' in screen.lines[-2]
    screen.see('搜索', '1/1 行', keys=SEARCH + 'row-247')
    screen.see('草稿不为空', keys=COPY)
    screen.see('返回镜像', keys='\x1b')
    assert call('status', sid)['proposal_count'] == 2 and not source.writes
    screen.see('返回镜像', keys='\x15', until=lambda _: 'EDGE' not in screen.lines[-2])
    screen.see('直接输入', keys=BOARD)
    print('ok  ASCII case toggle, quote into unarmed draft, no automatic publication or write')


def find_frames(screen, source, call, sid):
    screen.see('本地只读', 'row-447', keys=REPLAY)
    screen.see('跨帧搜索', '1/1', '持续输出', keys='/持续输出')
    screen.see('本地只读', 'row-447', keys='\x1b')
    screen.see('跨帧搜索', '无匹配', keys='/flash')
    screen.see('1/1', '备用屏', 'FLASH 结果', keys='\t')
    # Neither a queued End after jumping nor a Return after quoting may
    # reach the live screen, a proposal, or a terminal write.
    screen.see('本地只读', '行 4 列 105', '备用屏', 'FLASH 结果', keys='\r' + END + DISCARD)
    screen.see('回放搜索', '1/1 行', 'FLASH 结果', keys=SEARCH + '结果')
    screen.see('本地只读', '行 4', 'FLASH 结果', keys='\x1b')
    screen.see('跨帧搜索', '1/1', 'FLASH 结果', keys='/结果')
    screen.see('已引用到草稿', '返回镜像', keys=COPY + DISCARD)
    assert 'FLASH 结果' in screen.lines[-2]
    screen.see('返回镜像', keys='\x15', until=lambda _: 'FLASH 结果' not in screen.lines[-2])
    screen.see('直接输入', 'row-547', keys=BOARD)
    assert source.history == ['older'] and not source.writes
    assert call('status', sid)['proposal_count'] == 2
    print('ok  replay-wide search, scroll deduplication, alternate grid jump and safe quote')


def replay(screen, source, call, sid):
    source.version = 2
    screen.see('直接输入', 'row-347')
    source.version = 3
    screen.see('直接输入', 'row-447')
    screen.see('本地只读', '备用屏', 'row-347', keys=REPLAY)
    screen.see('本地只读', 'row-247', keys=LEFT)
    screen.see('本地只读', '备用屏', 'row-347', keys=RIGHT)
    source.version = 4
    screen.see('新输出', 'row-347', keys='\x14' + BOARD + DISCARD)
    assert not call('status', sid)['focus']
    screen.see('回放搜索', 'row-340', '1/1 行', keys=SEARCH + 'row-340')
    screen.see('没有更早的历史', keys=PGUP)
    assert source.history == ['older']
    screen.see('已引用到草稿', '返回镜像', keys=COPY + DISCARD)
    assert 'EDGE' in screen.lines[-2]
    screen.see('返回镜像', keys='\x15', until=lambda _: 'EDGE' not in screen.lines[-2])
    screen.see('直接输入', 'row-547', keys=BOARD)
    find_frames(screen, source, call, sid)
    screen.see('本地只读', 'row-447', keys=REPLAY)
    screen.see('本地只读', 'row-547', '1/1', keys='\x15')
    screen.see('直接输入', 'row-547', keys=END + DISCARD)
    screen.see('本地只读', '1/1', keys=REPLAY)
    screen.see('直接输入', keys=REPLAY + DISCARD)
    screen.see('本地只读', keys=REPLAY)
    screen.see('回放搜索', keys=SEARCH)
    assert call('pause', sid)['input_paused']
    assert not call('resume', sid)['input_paused']
    screen.see('输入已恢复', 'row-547')
    screen.see('直接输入', keys=DISCARD + BOARD + DISCARD)
    assert not source.writes and call('status', sid)['proposal_count'] == 2
    print('ok  vanished alternate screen, replay navigation, local search, quote, clear and exits')


def proposals(screen, source, call, sid):
    def listing():
        text = screen.see('提案列表', 'idea-new', 'idea-old', keys=PROPOSALS)
        assert text.index('idea-new') < text.index('idea-old')

    listing()
    screen.see('预览 #1', keys=DOWN)
    # Preserve the selected proposal across an arrival. Removing the
    # selection must not silently retarget a queued Enter or copy.
    call('propose', sid, 'idea-live', '--name', 'another')
    screen.see('预览 #1', 'idea-live')
    screen.see('预览 #3', keys=HOME)
    call('resolve', sid, '3')
    text = screen.see('提案已移除')
    assert 'idea-live' not in text
    screen.see('提案已移除', keys='\r' + COPY)
    screen.see('预览 #2', keys=UP)
    screen.see('提案详情', 'idea-old', keys=DOWN + '\r')
    screen.see('直接输入', keys=BOARD + DISCARD)
    listing()
    screen.see('直接输入', keys=PROPOSALS + DISCARD)
    listing()
    screen.see('直接输入', keys='\x1b')
    assert not source.writes, source.writes

    listing()
    screen.see('返回镜像', 'idea-old', keys=END + COPY,
               until=lambda _: 'idea-old' in screen.lines[-2])
    screen.see('idea-old-keep', keys='-keep')
    screen.see('直接输入', keys=BOARD)
    listing()
    screen.see('草稿不为空', 'idea-old', keys=HOME + COPY)
    screen.see('直接输入', keys='\x1b')
    screen.see('返回镜像', 'idea-old-keep', keys=BOARD)
    assert 'idea-old-keep' in screen.lines[-2]
    screen.see('直接输入', keys=BOARD + DISCARD)
    assert not source.writes, source.writes
    print('ok  proposal order, arrivals, removal, details, copy, draft and exit boundaries')


def protection(screen, source):
    screen.see('会话信息', keys=INFO)
    screen.see('本地只看已开启', keys='\t')
    screen.see('本地只看', keys=INFO, until=lambda text: '会话信息' not in text)
    screen.see('按键未发送', keys=DISCARD)
    screen.see('回看', keys=REVIEW)
    screen.see('本地只看', keys=END + DISCARD)
    screen.see('idea-new', 'idea-old', keys=PROPOSALS)
    screen.see('本地只看', keys=PROPOSALS + DISCARD)
    screen.see('返回镜像', 'idea-old-keep', keys=BOARD)
    assert not source.writes, source.writes
    screen.see('会话信息', keys=INFO)
    screen.see('Tab 开启本地只看', keys='\t')
    screen.see('返回镜像', 'idea-old-keep', keys=INFO)
    screen.see('直接输入', keys=BOARD + DISCARD)
    screen.child.send('normal')
    wait(lambda: source.writes)
    print('ok  local read guard, draft survives navigation and separate fresh typing is admitted')


def run(binary, work):
    env = dict(PATH=os.defpath, LANG='C.UTF-8', HOME=str(work), XDG_RUNTIME_DIR=str(work))
    cli = [str(binary), 'terminal', 'session']
    source = Source()

    def call(*args):
        return json.loads(sp.check_output([*cli, *args, '--json'], cwd=work, env=env,
                                          stdin=sp.DEVNULL, timeout=6))

    with ExitStack() as cleanup:
        broker = cleanup.enter_context(sp.Popen([*cli, 'serve', '--apps', 'frost', '--allow-input'],
                                               cwd=work, env=env, stdin=sp.DEVNULL))
        cleanup.callback(broker.terminate)
        path = work / 'jterm-remote-v1/frost.sock'
        wait(path.is_socket)
        peer = cleanup.enter_context(socket.socket(socket.AF_UNIX))
        peer.connect(str(path))
        pool = cleanup.enter_context(ThreadPoolExecutor(max_workers=1))
        worker = pool.submit(source.serve, peer)
        cleanup.callback(worker.result, timeout=3)
        cleanup.callback(peer.shutdown, socket.SHUT_RDWR)
        wait(lambda: call('list')['panes'] == [source.pane])
        sid = call('share', source.pane['id'], '--role', 'edit')['id']
        for idea in ['idea-old', 'idea-new']:
            call('propose', sid, idea, '--name', 'guest')
        with pexpect.spawn(cli[0], cli[1:] + ['mirror', sid], cwd=str(work), env=env,
                           dimensions=SIZE, encoding='utf-8', timeout=6, echo=False) as child:
            screen = Screen(child)
            review(screen, source)
            quotation(screen, source, call, sid)
            replay(screen, source, call, sid)
            proposals(screen, source, call, sid)
            protection(screen, source)
            child.sendcontrol('q')
            child.expect(pexpect.EOF)
            child.close()
            assert child.exitstatus == 0
        assert source.writes == [dict(kind='text', text='normal', submit=False)], source.writes
        assert call('status', sid)['proposal_count'] == 2
        call('stop', sid)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--jwm-remote', type=Path, required=True)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires assertions')
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir='/tmp') as tmp:
        run(args.jwm_remote.resolve(), Path(tmp))
