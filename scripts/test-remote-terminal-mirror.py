#!/usr/bin/env python3
"""Exercise real shared terminal mirrors in a private X server and network.

Use --matrix for all 20 directed pairs, --relay for an extra Ember using
a private relay, and --native for the Frost and Ember tab menus. Requires
the sibling jterm_core checkout, Xvfb, xdotool, ip and (for --native) xclip.
"""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess as sp
import sys
import tempfile
import time


def screenshot(h, win, name):
    time.sleep(.5)
    if h.args.screenshots:
        path = h.args.screenshots / (name + '.png')
        sp.run(['import', '-window', win, str(path)], env=h.env['studio'],
               check=True, timeout=5)


def native_pair(h, run, focus, x, wait, original):
    """Share the exact right-clicked Frost tab and mirror from Ember's menu."""
    h.launch('studio', 'ember')
    wait((h.path / 'studio/ember/received').exists, 'Ember prompt')

    def menu(win, app, tab, item):
        x('mousemove', '--window', win, '110', str(tab), 'sleep', '0.2', 'click', '3')
        screenshot(h, win, app + '-menu')
        x('mousemove', '--window', win, '184', str(item), 'sleep', '0.2', 'click', '1')
        screenshot(h, win, app + '-session')

    frost = focus('studio', 'frost')
    x('key', 'ctrl+shift+t')
    wait((h.path / 'studio/frost/received2').exists, 'Frost sibling')
    menu(frost, 'frost', 127, 231)
    # The third permission can be selected with a click. It still needs
    # an explicit typed confirmation before anyone can execute commands.
    x('mousemove', '--window', frost, '535', '381', 'click', '1')
    time.sleep(.2)
    x('type', 'edit')
    x('key', 'Return', 'Return')
    screenshot(h, frost, 'frost-shared')
    room, = wait(lambda: run('list')['sessions'], 'shared session from Frost tab')
    assert room['pane'] == original['id'] and room['role'] == 'edit', room
    sid = room['id']
    ember = focus('studio', 'ember')
    menu(ember, 'ember', 109, 391)
    x('key', '1', 'Return')  # Select the single entry in the shared pool.
    wait(lambda: 'Ember' in run('snapshot', sid)['members'], 'native Ember mirror')
    focus('studio', 'frost')
    x('key', 'r', 'Return')
    screenshot(h, frost, 'frost-members')
    focus('studio', 'ember')
    return sid


def exercise(h, lab, source, targets, native=False):
    wait, text = lab['eventually'], lab['text']
    host = h.env['studio']
    cli = [h.jwm, 'terminal', 'session']
    gateways = {}

    def connect(machine):
        pair = h.path / (machine + '-phone.json')
        gateway = h.start(machine + '-gateway', h.env[machine], h.jwm, 'terminal', 'serve',
                          '--apps', 'all', '--name', machine, '--allow-input',
                          '--pair-file', pair, '--listen', '127.0.0.1:0')
        wait(pair.exists, 'phone invitation')
        client = lab['Phone'](pair)
        gateways[machine] = (client, gateway)
        return client

    phone = connect('studio')
    clients = {}

    def run(*args):
        result = sp.run([*cli, *args, '--json'], cwd=h.path, env=host, stdin=sp.DEVNULL,
                        capture_output=True, timeout=15, text=True)
        assert not result.returncode, (args, result.stderr)
        return json.loads(result.stdout)

    def x(*parts):
        proc = sp.run(['xdotool', *parts], env=host, capture_output=True, text=True, timeout=6)
        if proc.returncode and parts[0] != 'search':
            raise RuntimeError(f'xdotool {parts}: {proc.stderr}')
        return proc.stdout.strip()

    def focus(machine, app):
        pid = str(h.apps[machine, app].pid)
        win = wait(lambda: x('search', '--onlyvisible', '--pid', pid), app + ' window')
        x('windowraise', win, 'windowfocus', '--sync', win, 'sleep', '0.2')
        return win

    def send(value, submit=False, client=phone):
        client.send({'kind': 'text', 'text': value, 'submit': submit})

    def choose(pane, *values):
        machine = clients.get(pane['id'], 'studio')
        client = gateways[machine][0]
        try:
            client.choose(machine, pane, lambda f: all(value in text(f) for value in values))
        except RuntimeError as err:
            raise AssertionError((source, pane['app'], values, text(client.read()))) from err
        return client

    def visitor(machine, app, invite=None):
        # The mirror is the foreground command of an actual second terminal.
        # Its phone pane lets us observe the rendered screen independently.
        if invite:
            # A different runtime has no access to the studio's local broker.
            client = connect(machine)
            args = [*cli, 'mirror', '--name', 'Ember-relay', '--invite', invite,
                    '--relay-key-file', h.key]
        else:
            client = phone
            h.env[machine]['XDG_RUNTIME_DIR'] = host['XDG_RUNTIME_DIR']
            args = [*cli, 'mirror', sid, '--name', app.title()]
        h.args.fixture_script = Path(__file__).resolve()
        (h.path / machine / (app + '.json')).write_text(json.dumps(list(map(str, args))))
        h.launch(machine, app)
        pid = h.apps[machine, app].pid
        pane = wait(lambda: next((p for p in client.post('list')['machines'][0]['panes']
                                  if p['pid'] == pid and p['app'] == app), None), app + ' mirror pane')
        clients[pane['id']] = machine if invite else 'studio'
        return pane

    def check_bytes(expected):
        try:
            wait(lambda: report.read_bytes() == expected, source + ' PTY bytes', timeout=6)
        except RuntimeError as err:
            raise AssertionError((expected, report.read_bytes())) from err

    h.launch('studio', source)
    original = h.await_apps(phone)['studio', source]
    prompt = source + ' · studio'
    choose(original, prompt)
    report = h.path / 'studio' / source / 'received'
    expected = b''
    assert report.read_bytes() == expected
    if native:
        sid = native_pair(h, run, focus, x, wait, original)
        mirrors = {}
    else:
        sid = run('share', original['id'], '--role', 'edit')['id']
        mirrors = {app: visitor('lab', app) for app in targets}
        if source == 'frost' and h.args.relay:
            h.start_relay()
            invite = h.path / 'office.invite'
            h.start('invite', host, *cli, 'invite', sid, '--role', 'edit',
                    '--relay', 'office@' + h.relay, '--relay-key-file', h.key, '--output', invite)
            wait(lambda: 'registered at relay' in (h.path / 'invite.log').read_text(),
                 'Ember mirror relay registration')
            mirrors['relay'] = visitor('office', 'ember', invite)
        for pane in mirrors.values():
            choose(pane, prompt, '镜像', '直接输入')

    def snapshot():
        return run('snapshot', sid)

    def seen(value):
        for pane in mirrors.values():
            choose(pane, value)
        choose(original, value)

    # Deliver different Unicode input through every mirror. Check exact bytes,
    # including duplicate delivery, and all viewers' renders in both directions.
    for app, pane in mirrors.items():
        value = app + '-分身'
        # Drive the actual mirror's terminal decoder, then verify the source
        # adapter independently encoded exactly one physical key.
        choose(pane, prompt).send(dict(kind='chord', key='left', shift=True))
        expected += b'\x1b[1;2D'
        check_bytes(expected)
        choose(pane, prompt).send(dict(kind='chord', key='right', ctrl=True, shift=True))
        expected += b'\x1b[1;6C'
        check_bytes(expected)
        # Hand off only after all four mirrors display this writer's final
        # marker. A receipt at the source alone cannot advance a peer's turn.
        send(value, submit=True, client=choose(pane, prompt))
        expected += value.encode() + b'\r'
        check_bytes(expected)
        seen(value)
    if mirrors:
        print('ok ', source, 'Shift+Left and Ctrl+Shift+Right from each mirror, exact PTY bytes')
    if native:
        # Type into the original tab itself with the other two still open.
        frost = focus('studio', 'frost')
        x('mousemove', '--window', frost, '110', '127', 'click', '1')
        x('type', 'Frost  ')
        expected += b'Frost  '
        check_bytes(expected)
        # Menu interactions can outlive the phone's last frame. Observe
        # the source again before issuing a new phone input grant.
        choose(original, 'Frost  ')
    send('源端更新')
    expected += '源端更新'.encode()
    check_bytes(expected)
    seen('源端更新')
    if source == 'frost':
        win = focus('studio' if native else 'lab', 'ember')
        if native:
            x('mousemove', '1500', '900')
        x('key', 'ctrl+b')
        if native:
            screenshot(h, win, 'ember-review')
        else:
            choose(mirrors['ember'], '回看', '源端更新')
        x('key', 'End')
        if not native:
            choose(mirrors['ember'], '直接输入')
        time.sleep(.15)
        x('key', 'ctrl+f')
        x('type', 'studio')
        if native:
            screenshot(h, win, 'ember-search')
        else:
            choose(mirrors['ember'], '搜索', '1/1 行')
        x('key', 'Return', 'ctrl+t')
        assert not snapshot().get('focus')
        check_bytes(expected)
        x('key', 'Escape')
        time.sleep(.2)
        x('key', 'ctrl+t')
        wait(lambda: snapshot().get('focus') == {'holder': 'Ember', 'mine': False},
             'Ember requests input focus')
        if 'relay' in mirrors:
            peer = choose(mirrors['relay'], 'Ember 专注中')
            send('ignored', submit=True, client=peer)
            choose(mirrors['relay'], '按键未发送')
            check_bytes(expected)
        if native:
            clipboard = h.path / 'paste'
            clipboard.write_text('  Ember  同步分身')
            h.start('xclip', host, 'xclip', '-selection', 'clipboard', '-silent', clipboard)
            time.sleep(.5)
            x('key', 'ctrl+shift+v')
            expected += clipboard.read_bytes()
            check_bytes(expected)
            if h.args.screenshots:
                x('mousemove', '1500', '900')  # keep tab tooltips out of both frames
                screenshot(h, win, 'ember-live')
                x('key', 'ctrl+o')
                screenshot(h, win, 'ember-info')
                x('key', 'ctrl+o')
                screenshot(h, focus('studio', 'frost'), 'frost-live')
                focus('studio', 'ember')
        x('key', 'Return')
        x('type', '--delay', '12', 'hello')
        x('key', 'Up', 'BackSpace', 'ctrl+c', 'Return')
        expected += b'\rhello\x1b[A\x7f\x03\r'
        check_bytes(expected)
        seen('hello')
        send('jtr-app-mode')
        expected += b'jtr-app-mode'
        seen('KEYS:APP')
        if native:
            screenshot(h, win, 'ember-echo')
        x('key', 'Up', 'BackSpace')
        expected += b'\x1bOA\x08'
        check_bytes(expected)
        x('key', 'ctrl+t')
        wait(lambda: not snapshot().get('focus'), 'Ember releases input focus')
        run('propose', sid, 'agent-idea', '--name', 'agent')
        x('key', 'ctrl+g')
        if native:
            screenshot(h, win, 'ember-board')
        else:
            choose(mirrors['ember'], 'agent-idea')
        x('type', 'mirror-idea')
        x('key', 'Return')
        ideas = {('agent', 'agent-idea'), ('Ember', 'mirror-idea')}
        wait(lambda: {(p['author'], p['text']) for p in snapshot()['proposals']} == ideas,
             'parallel proposals with independent authors')
        assert report.read_bytes() == expected
        x('key', 'ctrl+p')
        if native:
            screenshot(h, win, 'ember-proposals')
        else:
            choose(mirrors['ember'], '提案列表', 'agent-idea', 'mirror-idea')
        x('key', 'Escape')
        time.sleep(.2)
        x('key', 'ctrl+g')
        if native:
            registered = sorted(p['app'] for p in run('list')['panes'])
        else:
            choose(mirrors['ember'], '直接输入')
        x('type', 'back')
        expected += b'back'
        check_bytes(expected)
        if not native:
            assert run('pause', sid)['input_paused']
            for pane in mirrors.values():
                blocked = choose(pane, '输入已暂停')
                send('must-be-ignored', submit=True, client=blocked)
            check_bytes(expected)
            extended = run('extend', sid, '--minutes', '15')
            assert extended['input_paused'] and extended['remaining_seconds'] > 7200
            assert not run('resume', sid)['input_paused']
            for app, pane in mirrors.items():
                choose(pane, '输入已恢复')
                focus('office' if app == 'relay' else 'lab', 'ember' if app == 'relay' else app)
                x('key', 'ctrl+g')
                choose(pane, '直接输入')
            focus('lab', 'ember')
            check_bytes(expected)
            print('ok  local search, pause, extend and confirmed resume across live mirrors')
        x('key', 'ctrl+bracketright' if native else 'ctrl+q')
        wait(lambda: 'Ember' not in snapshot()['members'], 'mirror detached')
        choose(original, 'back')
        send('still-live')
        expected += b'still-live'
        check_bytes(expected)
        print('ok  Ember keyboard, proposal board, detach leaves Frost running')

    if 'relay' in mirrors:
        # Drop a real relay while holding focus and editing an unsent local
        # proposal. No key from the outage or the paused screen may leak.
        remote = mirrors['relay']
        focus('office', 'ember')
        choose(remote, '直接输入')
        x('key', 'ctrl+t')
        choose(remote, '专注输入')
        x('key', 'ctrl+g')
        x('type', 'unfinished')
        choose(remote, 'unfinished')
        invite.unlink()  # a reconnect must keep the original in-memory route
        lab['stop'](h.relay_server)
        choose(remote, '正在重连')
        wait(lambda: not snapshot().get('focus'), 'lost connection releases input focus')
        x('type', 'during-outage')
        x('key', 'Return')
        choose(original, 'still-live')
        send('while-away', submit=True)
        expected += b'while-away\r'
        check_bytes(expected)
        h.start_relay()
        choose(remote, '已重连', 'unfinished', 'while-away')
        x('type', 'paused')
        x('key', 'Return')
        assert not snapshot().get('focus')
        x('key', 'ctrl+g')
        choose(remote, 'unfinished', '返回镜像')
        x('key', 'Return')
        wait(lambda: any(p['text'] == 'unfinished' for p in snapshot()['proposals']),
             'explicit proposal after reconnect')
        assert len(snapshot()['proposals']) == 3
        x('key', 'ctrl+g')
        choose(remote, '直接输入')
        x('type', 'resumed')
        expected += b'resumed'
        check_bytes(expected)
        choose(remote, 'resumed')
        print('ok  relay outage, draft preserved, focus released, blocked input discarded, fresh mirror')
    if source in ('anvil', 'forge') and not native:
        # Exercise scrolling on all five native emulators. Independent
        # phone projections must show the same consecutive, ordered tail.
        choose(original, '源端更新')
        for i in range(48):
            value = f'滚动第{i:03}行'
            send(value, submit=True)
            expected += value.encode() + b'\r'
            # Wait for the source frontend to consume each synthetic
            # input. A busy phone grant must never be treated as a receipt.
            wait(lambda: phone.echoed(value), 'source row ' + value, interval=.025)
        check_bytes(expected)
        seen(value)
        for i in range(48, 51):
            value = f'滚动第{i:03}行'
            send(value, submit=True)
            expected += value.encode() + b'\r'
            seen(value)
        for pane in mirrors.values():
            visible = text(choose(pane, '直接输入', value).frame)
            tail = [visible.rfind(f'滚动第{n:03}行') for n in range(43, 51)]
            assert tail[0] >= 0 and tail == sorted(set(tail)), (pane['app'], tail)
        check_bytes(expected)
        print('ok  consecutive scrolling rows and pinned header in every mirror')
    run('stop', sid)
    if native:
        # A mirror cannot itself be shared, nor can a phone approve an owner prompt.
        assert registered == ['ember', 'frost', 'frost'], registered
        assert not (h.path / 'studio/frost/received2').read_bytes()
        assert not (h.path / 'studio/ember/received').read_bytes()
    if source == 'frost' and not native:
        sid = run('share', original['id'], '--role', 'view')['id']
        readonly = visitor('vault', 'ember')
        choose(readonly, 'still-live', '镜像', '只读')
        send('blocked')
        focus('vault', 'ember')
        x('key', 'Up', 'Return')
        choose(original, 'still-live')
        send('live-view')
        expected += b'live-view'
        choose(readonly, 'live-view')
        assert report.read_bytes() == expected
        assert not snapshot()['proposals']
        run('stop', sid)
        print('ok  read-only mirror receives updates and cannot type')
    assert not run('list')['sessions']
    assert report.read_bytes() == expected
    for client, gateway in gateways.values():
        client.post('disconnect', expected=204)
        assert gateway.wait(timeout=10) == 0
    print('ok ', source, '→', ', '.join(targets), 'native menus' if native else 'direct mirrors')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', required=True, type=Path)
    parser.add_argument('--core-dir', type=Path, default=Path(__file__).resolve().parents[2] / 'jterm_core')
    parser.add_argument('--jwm-remote', type=Path)
    parser.add_argument('--matrix', action='store_true')
    parser.add_argument('--relay', action='store_true')
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--screenshots', type=Path, help='save native menu images (requires import)')
    parser.add_argument('--inside', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    lab = runpy.run_path(str(args.core_dir / 'scripts/native-terminal-remote-smoke.py'))
    if not args.inside:
        with tempfile.TemporaryDirectory(prefix='jtm-x-') as tmp:
            return sp.call(['unshare', '--user', '--map-current-user', '--keep-caps',
                            '--net', '--pid', '--fork', '--mount-proc', 'sh', '-ec',
                            'ip link set lo up; xvfb-run -a -s "-screen 0 1650x1050x24 -nolisten tcp" "$@"; exit $?',
                            'sh', sys.executable, '-Bu', *sys.argv, '--inside'],
                           env=lab['private_env'](Path(tmp)))
    display = int(os.environ['DISPLAY'].split(':')[-1])
    pid = int(Path(f'/tmp/.X{display}-lock').read_text())
    if (Path(f'/proc/{pid}/exe').resolve().name != 'Xvfb'
            or {name for _, name in socket.if_nameindex()} != {'lo'}):
        parser.error('test requires Xvfb and a loopback-only network')
    args.bin_dir = args.bin_dir.resolve()
    if args.relay_binary:
        args.relay_binary = args.relay_binary.resolve()
    args.backend, args.mode, args.netns, args.tabs = 'x11', 'raw', False, False
    pairs = []
    if args.matrix:
        pairs = [(app, [other for other in lab['APPS'] if other != app], False)
                 for app in sorted(lab['APPS'])]
    elif not args.native or args.relay:
        pairs.append(('frost', ['ember'], False))
    if args.native:
        pairs.append(('frost', ['ember'], True))
        if args.screenshots:
            args.screenshots.mkdir(mode=0o700, parents=True, exist_ok=True)
    for source, targets, native in pairs:
        with tempfile.TemporaryDirectory(prefix='jtm-', dir='/tmp') as tmp, ExitStack() as stack:
            h = lab['Harness'](Path(tmp), argparse.Namespace(**vars(args)), stack)
            if args.jwm_remote:
                h.jwm = args.jwm_remote.resolve()
            if native:
                # Native menus resolve this exact helper by name via PATH.
                (h.path / 'jwm-remote').symlink_to(h.jwm)
                env = h.env['studio']
                env['PATH'] = str(h.path) + os.pathsep + env['PATH']
            exercise(h, lab, source, targets, native)
    return 0


if __name__ == '__main__':
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == '--fixture':
        args = json.loads(Path(sys.argv[2]).with_suffix('.json').read_text())
        os.execv(args[0], args)
    sys.exit(main())
