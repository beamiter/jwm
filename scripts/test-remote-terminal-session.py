#!/usr/bin/env python3
"""Exercise shared PTYs, multiple relay invitations and the five native join clients.

Run with --bin-dir DIR as for jterm_core/scripts/native-terminal-remote-smoke.py.
Optionally pass --jwm-remote PATH for a development build and --relay-binary PATH
for an older relay. Requires Linux unprivileged user namespaces, ip and Xvfb.
Uses a private loopback network, test credentials, private D-Bus and temporary
homes. The source PTYs echo raw input into per-pane receipt files.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess as sp
import sys
import tempfile


def records(log):
    """Only parse complete NDJSON records while the writer is alive."""
    for line in log.read_bytes().split(b'\n')[:-1]:
        yield json.loads(line)


def exercise_agent(h, lab, invitation, sid, turn):
    """Use one persistent guest for independent proposals and PTY updates."""
    wait = lab['eventually']
    log = h.path / 'agent.ndjson'
    with log.open('wb') as output:
        proc = sp.Popen([h.jwm, 'terminal', 'session', 'agent', *invitation, '--name', 'alice'],
                        env=h.env['office'], cwd=h.path, stdin=sp.PIPE, stdout=output,
                        start_new_session=True, text=True)
    h.stack.callback(lab['stop'], proc)

    def update(predicate):
        def find():
            assert proc.poll() is None, log.read_text()
            return next((r for r in records(log) if r['status'] == 'state' and predicate(r)), None)
        return wait(find, 'agent snapshot')

    def command(**values):
        print(json.dumps(values), file=proc.stdin, flush=True)

    state = update(lambda r: r['turn'] == turn)
    assert state['id'] == sid and 'alice' in state['members']
    frame = state['frame']
    write = dict(op='write', generation=frame['generation'], alternate=frame['alternate'],
                 input=dict(kind='text', text='agent-write', submit=True))
    print('{', file=proc.stdin)
    command(op='list')
    command(op='propose', text='agent-idea', turn=turn)
    state = update(lambda r: any(p['text'] == 'agent-idea' for p in r['proposals']))
    proposal = next(p for p in state['proposals'] if p['text'] == 'agent-idea')
    assert proposal['author'] == 'alice'
    command(**write, turn=turn)
    update(lambda r: r['turn'] == turn + 1 and 'agent-write' in lab['text'](r['frame']))
    command(**write, turn=turn)
    command(op='resolve', id=proposal['id'])
    proc.stdin.close()
    assert proc.wait(timeout=10) == 0
    receipts = [(r['line'], r['status']) for r in records(log) if r['status'] != 'state']
    assert receipts == [(1, 'error'), (2, 'error'), (3, 'ok'), (4, 'ok'), (5, 'error'), (6, 'ok')], receipts
    print('ok  persistent relay agent, independent snapshots and receipts, stale turn refused, EOF')


def exercise(h, lab):
    wait, text = lab['eventually'], lab['text']
    host, guest = h.env['studio'], h.env['office']
    cli = [h.jwm, 'terminal', 'session']
    h.start_relay()
    pair = h.path / 'phone.json'
    gateway = h.start('gateway', host, h.jwm, 'terminal', 'serve', '--apps', 'all',
                      '--name', 'studio', '--allow-input', '--allow-open', '--pair-file', pair,
                      '--relay', 'mobile@' + h.relay, '--relay-key-file', h.key)
    wait(pair.exists, 'phone invitation')
    phone = lab['Phone'](pair)
    assert phone.address == h.https
    for app in lab['APPS']:
        h.launch('studio', app)
    catalog = h.await_apps(phone)
    sources = {app: catalog['studio', app] for app in lab['APPS']}
    receipts = {app: h.path / 'studio' / app / 'received' for app in sources}
    for app, pane in sources.items():
        phone.choose('studio', pane, lambda f: app in text(f) and f['writable'])
        assert not receipts[app].read_bytes()
    print('ok  five raw PTYs and paired phone via loopback relay')

    def command(*args, env=host):
        return sp.run([*cli, *args, '--json'], cwd=h.path, env=env, stdin=sp.DEVNULL,
                      capture_output=True, timeout=15, text=True)

    def run(*args, env=host, reject=False):
        result = command(*args, env=env)
        if reject:
            assert result.returncode and 'Usage:' not in result.stderr, result
            return
        assert result.returncode == 0, (args, result.stderr)
        return json.loads(result.stdout)

    def invite(sid, role, name):
        path = h.path / (name + '.json')
        # Only one participant uses the previous invitation proxy. Others
        # on the very same broker can negotiate incremental replies.
        binary = h.jwm
        if name == 'thinker' and h.args.legacy_invite_binary:
            binary = h.args.legacy_invite_binary.resolve()
            print('testing Forge through a previous invitation host')
        proc = h.start(name, host, binary, 'terminal', 'session', 'invite', sid, '--role', role,
                       '--relay', name + '@' + h.relay, '--relay-key-file', h.key,
                       '--output', path)
        log = h.path / (name + '.log')

        def registered():
            assert proc.poll() is None, log.read_text()
            return 'registered at relay' in log.read_text()

        wait(registered, name + ' relay registration')
        assert path.stat().st_mode & 0o077 == 0
        assert 'relay_key' not in json.loads(path.read_text())
        return ['--invite', path, '--relay-key-file', h.key]

    def stop(sid):
        assert run('stop', sid) == {'status': 'ok'}
        run('snapshot', sid, reject=True)

    def watch(sid):
        proc = h.start('local-watch', host, *cli, 'watch', sid, '--name', 'watcher')
        log = h.path / 'local-watch.log'

        def seen(marker):
            def check():
                assert proc.poll() is None, log.read_text()
                for snapshot in records(log):
                    assert snapshot['id'] == sid
                    if marker in text(snapshot['frame']):
                        return True
            wait(check, 'watch update ' + marker)
        return proc, seen

    listed = run('list')
    assert not listed['sessions']
    assert {p['id'] for p in listed['panes']} == {p['id'] for p in sources.values()}

    def open_session(app):
        pane = sources[app]
        session = run('share', pane['id'], '--role', 'edit', '--title', app + '协作')
        assert session['pane'] == pane['id'] and session['role'] == 'edit'
        assert run('list')['sessions'] == [session]
        return session['id']

    for app, pane in sources.items():
        sid = open_session(app)
        frame = run('snapshot', sid[:8])['frame']
        assert app + ' · studio' in text(frame)
        assert 'HIDDEN_SECRET' not in str(frame) and 'private.invalid' not in str(frame)
        phone.choose('studio', pane)
        draft = '方案-' + app
        run('propose', sid, draft, '--name', 'alice')
        state = run('snapshot', sid)
        proposal, = state['proposals']
        assert proposal['text'] == draft and proposal['author'] == 'alice'
        assert state['turn'] == 0 and not receipts[app].read_bytes()
        run('resolve', sid, str(proposal['id']))
        assert not run('snapshot', sid)['proposals']
        run('send', sid, 'client-' + app, '--turn', '0')
        run('send', sid, 'stale', '--turn', '0', reject=True)
        run('key', sid, 'enter', '--turn', '1')
        wait(lambda: receipts[app].read_bytes() == b'client-' + app.encode() + b'\r', app + ' exact bytes')
        wait(lambda: phone.echoed('client-' + app), 'phone sees session input ' + app)
        assert run('snapshot', sid)['turn'] == 2
        stop(sid)
        print('ok ', app, 'proposal and resolution, stale turn refused, PTY bytes, phone echo, stop')

    source = 'anvil'
    # Make the shared PTY a background tab with a foreground sibling in
    # the very same window. No guest should read or type in that sibling.
    before = phone.post('list', catalog_revision=0)
    phone.seq += 1
    opened = phone.post('open', dict(machine='studio', seq=phone.seq, revision=before['revision'],
                                     target=dict(kind='tab', pane=sources[source]['id']), start='shell'))
    assert opened['status'] == 'opened', opened
    sibling = wait(lambda: next((p for p in run('list')['panes'] if p['id'] == opened['pane']), None),
                   'sibling tab registration')
    assert sibling['pid'] == sources[source]['pid'] and sibling['number'] != sources[source]['number']
    other = receipts[source].with_name('received2')
    wait(other.exists, 'second raw PTY')
    phone.choose('studio', sibling, lambda f: source in text(f))
    phone.send({'kind': 'text', 'text': 'private-sibling', 'submit': True})
    wait(lambda: phone.echoed('private-sibling'), 'foreground sibling only')
    sid = open_session(source)
    phone.choose('studio', sources[source])
    watcher, seen = watch(sid)
    seen('client-anvil')
    view = invite(sid, 'view', 'observer')
    edit = invite(sid, 'edit', 'editor')
    read = run('snapshot', *view, env=guest)
    assert read['id'] == sid and read['role'] == 'view'
    assert 'client-anvil' in text(read['frame']) and not read['frame']['writable']
    assert 'private-sibling' not in str(read) and sibling['id'] not in str(read)
    run('propose', *view, 'forbidden', env=guest, reject=True)
    run('send', *view, 'forbidden', '--turn', '0', env=guest, reject=True)
    run('chord', *view, 'left', '--shift', '--turn', '0', env=guest, reject=True)
    run('propose', *edit, '另一种方案', '--name', 'bob', env=guest)
    proposal, = run('snapshot', sid)['proposals']
    assert proposal['text'] == '另一种方案' and proposal['author'] == 'bob'
    assert receipts[source].read_bytes() == b'client-anvil\r'
    run('send', *edit, 'relay-write', '--turn', '0', '--submit', env=guest)
    seen('relay-write')
    wait(lambda: phone.echoed('relay-write'), 'phone sees relay write')
    run('send', sid, 'local-write', '--turn', '1', '--submit')
    seen('local-write')
    assert 'local-write' in text(run('snapshot', *view, env=guest)['frame'])
    phone.send({'kind': 'text', 'text': 'mobile-write', 'submit': True})
    seen('mobile-write')
    # The paired phone is an independent writer on this exact same PTY.
    assert run('snapshot', sid)['turn'] == 3
    run('send', sid, 'before-phone', '--turn', '2', reject=True)
    assert 'mobile-write' in text(run('snapshot', *edit, env=guest)['frame'])
    expected = b'client-anvil\rrelay-write\rlocal-write\rmobile-write\r'
    assert receipts[source].read_bytes() == expected

    # Each agent has read the same turn. Exactly one complete line can win
    # regardless of whether the relay or the local socket delivers it first.
    turn = run('snapshot', sid)['turn']
    flags = ['--submit', '--turn', str(turn)]
    with ThreadPoolExecutor(max_workers=2) as pool:
        future = pool.submit(command, 'send', *edit, 'guest-race', *flags, env=guest)
        local = command('send', sid, 'host-race', *flags)
        online = future.result()
    assert sum(p.returncode == 0 for p in (online, local)) == 1, (online, local)
    assert 'turn' in (online if online.returncode else local).stderr.lower()
    expected += b'host-race\r' if online.returncode else b'guest-race\r'
    assert run('snapshot', sid)['turn'] == turn + 1
    wait(lambda: receipts[source].read_bytes() == expected, 'single winning line')
    exercise_agent(h, lab, edit, sid, turn + 1)
    seen('agent-write')
    expected += b'agent-write\r'
    assert receipts[source].read_bytes() == expected
    # Owner input suspension must apply to an existing relay invitation,
    # including fresh joins. The separate phone grant stays usable.
    assert run('pause', sid)['input_paused']
    paused = run('snapshot', *edit, env=guest)
    assert not paused['frame']['writable'] and paused['role'] == 'edit'
    run('chord', *edit, 'left', '--shift', '--turn', str(paused['turn']), env=guest, reject=True)
    phone.choose('studio', sources[source])
    phone.send({'kind': 'text', 'text': 'phone-during-pause', 'submit': True})
    seen('phone-during-pause')
    expected += b'phone-during-pause\r'
    assert receipts[source].read_bytes() == expected
    assert not run('resume', sid)['input_paused']
    next_turn = run('snapshot', *edit, env=guest)['turn']
    assert next_turn == paused['turn'] + 2
    run('chord', *edit, 'left', '--shift', '--turn', str(next_turn), env=guest)
    expected += b'\x1b[1;2D'
    wait(lambda: receipts[source].read_bytes() == expected, 'single relay chord')
    print('ok  paused relay edit invitation, independent phone input, one resumed chord')
    stop(sid)
    watcher.wait(timeout=10)
    print('ok  two independent relay roles, local watcher, phone and same-turn input race')

    # A new share of the same pane must never reactivate earlier grants.
    readonly = run('share', sources[source]['id'], '--role', 'view')
    assert readonly['id'] != sid
    run('send', readonly['id'], 'blocked', '--turn', '0', reject=True)
    run('snapshot', *edit, env=guest, reject=True)
    stop(readonly['id'])
    assert receipts[source].read_bytes() == expected

    # Start five interactive clients as the foreground process of five real
    # terminals. The independent phone API drives their keyboard input and
    # observes the rendered TUI, never typing directly into the shared PTY.
    sid = open_session(source)
    h.env['lab']['XDG_RUNTIME_DIR'] = host['XDG_RUNTIME_DIR']
    h.args.fixture_script = Path(__file__).resolve()
    remote = {'anvil': invite(sid, 'edit', 'writer'),
              'forge': invite(sid, 'propose', 'thinker')}
    for app in sources:
        args = [*cli, 'join', *remote.get(app, [sid]), '--name', 'user-' + app]
        (h.path / 'lab' / (app + '.json')).write_text(json.dumps(list(map(str, args))))
        h.launch('lab', app)

    def visitor(app):
        pid = h.apps['lab', app].pid
        return next((p for p in phone.post('list')['machines'][0]['panes']
                     if p['pid'] == pid and p['app'] == app), None)

    visitors = {app: wait(lambda: visitor(app), app + ' viewer') for app in sources}
    run('send', sid, 'all-viewers', '--turn', '0', '--submit')
    for app, pane in visitors.items():
        phone.choose('studio', pane, lambda f: 'all-viewers' in text(f))
        draft = '方案-' + app
        phone.send({'kind': 'text', 'text': draft, 'submit': True})
        wait(lambda: any(p['text'] == draft and p['author'] == 'user-' + app
                         for p in run('snapshot', sid)['proposals']), app + ' TUI proposal')
        print('ok ', app, 'live join and proposal via', 'relay' if app in remote else 'local broker')
    expected += b'all-viewers\r'
    assert receipts[source].read_bytes() == expected
    assert len(run('snapshot', sid)['proposals']) == len(sources)
    assert {'user-' + app for app in sources} <= set(run('snapshot', sid)['members'])
    phone.choose('studio', visitors['anvil'])
    for label in ('仅文字', '文字+回车'):
        phone.send({'kind': 'key', 'key': 'ctrl_e'})
        wait(lambda: label in text(phone.read()), 'TUI mode ' + label)
    phone.send({'kind': 'text', 'text': 'edited-in-tui', 'submit': True})
    expected += b'edited-in-tui\r'
    wait(lambda: receipts[source].read_bytes() == expected, 'TUI write received once')
    for pane in visitors.values():
        phone.choose('studio', pane, lambda f: 'edited-in-tui' in text(f))

    # One visitor freezes the shared frame. Neither its local review nor
    # keystrokes while frozen should affect another visitor or the source.
    phone.choose('studio', visitors['aether'])
    phone.send({'kind': 'key', 'key': 'page_up'})
    wait(lambda: '回看 · 只读' in text(phone.read()), 'independent review')
    phone.send({'kind': 'text', 'text': 'ignored-in-review', 'submit': True})
    run('send', sid, 'new-output', '--turn', '2', '--submit')
    expected += b'new-output\r'
    phone.choose('studio', visitors['forge'], lambda f: 'new-output' in text(f))
    # Wait until this particular viewer has observed the live revision.
    # Otherwise an old frame could make the freeze assertion pass too early.
    frozen = phone.choose('studio', visitors['aether'], lambda f: '新输出' in text(f))
    assert '回看 · 只读' in text(frozen) and 'new-output' not in text(frozen)
    phone.send({'kind': 'key', 'key': 'end'})
    wait(lambda: 'new-output' in text(phone.read()), 'return to live')
    assert all(p['text'] != 'ignored-in-review' for p in run('snapshot', sid)['proposals'])
    stop(sid)
    for app in sources:
        lab['stop'](h.apps['lab', app])
        target = expected if app == source else b'client-' + app.encode() + b'\r'
        assert receipts[app].read_bytes() == target
    assert other.read_bytes() == b'private-sibling\r'
    print('ok  five simultaneous native joins, one background tab, independent review, sibling untouched')
    assert not run('list')['sessions']
    phone.post('disconnect', expected=204)
    assert gateway.wait(timeout=10) == 0

    # The same PTYs can register with a standalone broker after the phone
    # exits. A fresh registration must not inherit the phone's write grant.
    broker = h.start('standalone', host, *cli, 'serve', '--apps', 'all')
    socket_dir = Path(host['XDG_RUNTIME_DIR']) / 'jterm-remote-v1'
    wait(lambda: any(socket_dir.glob('*.sessions')), 'local session broker')
    pane_ids = {p['id'] for p in sources.values()} | {sibling['id']}
    panes = wait(lambda: (p if len(p := run('list')['panes']) == len(pane_ids) else None),
                 'original PTYs re-register')
    assert {p['id'] for p in panes} == pane_ids
    assert all(not p['writable'] for p in panes)
    pane = sources[source]['id']
    run('share', pane, '--role', 'edit', reject=True)
    sid = run('share', pane)['id']
    run('propose', sid, '可以讨论')
    proposal, = run('snapshot', sid)['proposals']
    run('resolve', sid, str(proposal['id']))
    assert not run('snapshot', sid)['proposals']
    run('send', sid, 'blocked', '--turn', '0', reject=True)
    assert receipts[source].read_bytes() == expected
    stop(sid)
    lab['stop'](broker)
    assert not list(socket_dir.glob('*.sessions'))
    print('ok  standalone broker, existing panes, proposals, no inherited write permission')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', required=True, type=Path)
    parser.add_argument('--core-dir', type=Path, default=Path(__file__).resolve().parents[2] / 'jterm_core')
    parser.add_argument('--jwm-remote', type=Path)
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--legacy-invite-binary', type=Path,
                        help='serve the Forge invitation with a previous jwm-remote')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    lab = runpy.run_path(str(args.core_dir / 'scripts/native-terminal-remote-smoke.py'))
    if os.getpid() != 1:
        with tempfile.TemporaryDirectory(prefix='jts-x-') as tmp:
            return sp.call(['xvfb-run', '-a', '-s', '-screen 0 1650x1050x24 -nolisten tcp',
                            'unshare', '--user', '--map-current-user', '--keep-caps',
                            '--net', '--pid', '--fork', '--mount-proc', 'sh', '-ec',
                            'ip link set lo up; exec "$@"', 'sh', sys.executable, '-Bu', *sys.argv],
                           env=lab['private_env'](Path(tmp)))
    if {name for _, name in socket.if_nameindex()} != {'lo'} or not os.environ.get('DISPLAY'):
        parser.error('test requires Xvfb and a loopback-only network')
    args.bin_dir = args.bin_dir.resolve()
    if args.relay_binary:
        args.relay_binary = args.relay_binary.resolve()
    args.backend, args.mode, args.netns, args.tabs = 'x11', 'raw', False, False
    with tempfile.TemporaryDirectory(prefix='jts-', dir='/tmp') as tmp, ExitStack() as stack:
        h = lab['Harness'](Path(tmp), args, stack)
        if args.jwm_remote:
            h.jwm = args.jwm_remote.resolve()
        exercise(h, lab)
    return 0


if __name__ == '__main__':
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == '--fixture':
        args = json.loads(Path(sys.argv[2]).with_suffix('.json').read_text())
        os.execv(args[0], args)
    sys.exit(main())
