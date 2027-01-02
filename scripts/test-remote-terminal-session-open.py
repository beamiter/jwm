#!/usr/bin/env python3
"""Open five real mirror windows from two local shares.

Requires the sibling jterm_core checkout, Linux user/network/PID namespaces,
Xvfb, xdotool, ip and pexpect. Run with --bin-dir DIR holding the five apps
and jwm-remote. Optionally select a development CLI with --jwm-remote PATH.
Add --native for an additional real Frost tab-menu → Ember window check.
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

import pexpect


def native_window(h, wait, run, x):
    """The native terminal reaps the entire PTY session on tab close."""
    h.launch('studio', 'frost')
    receipt = h.path / 'studio/frost/received'
    wait(receipt.exists, 'source PTY')
    source, = wait(lambda: run('list')['panes'], 'first Frost tab')
    pid = str(h.apps['studio', 'frost'].pid)
    window = wait(lambda: x('search', '--onlyvisible', '--pid', pid), 'Frost window')
    x('windowraise', window, 'windowfocus', '--sync', window, 'sleep', '0.25')
    x('key', 'ctrl+shift+t')
    sibling = receipt.with_name('received2')
    wait(sibling.exists, 'sibling PTY')
    x('mousemove', '--window', window, '110', '127', 'sleep', '0.2', 'click', '3')
    x('sleep', '0.5', 'mousemove', '--window', window, '184', '231', 'sleep', '0.2', 'click', '1')
    x('sleep', '0.7', 'key', '3', 'Return')
    x('type', 'edit')
    x('key', 'Return', 'Return')
    room, = wait(lambda: run('list')['sessions'], 'native share')
    assert room['pane'] == source['id'] and room['role'] == 'edit'
    sid = room['id']
    x('type', '--delay', '50', 'ember')
    x('key', 'Return')
    wait(lambda: 'Ember' in run('snapshot', sid)['members'], 'Ember after native picker exit')
    target = wait(lambda: x('search', '--onlyvisible', '--name', 'Ember'), 'new Ember window')
    x('windowraise', target, 'windowfocus', '--sync', target, 'sleep', '0.25')
    x('type', '--delay', '30', 'opened-from-frost')
    x('key', 'BackSpace', 'Up', 'Return')
    wait(lambda: receipt.read_bytes() == b'opened-from-frost\x7f\x1b[A\r', 'original PTY')
    assert not sibling.read_bytes()
    x('key', 'ctrl+q')
    wait(lambda: 'Ember' not in run('snapshot', sid)['members'], 'Ember detached')
    run('stop', sid)
    assert len(run('list')['panes']) == 2
    print('ok  native Frost background tab → Ember window, owner PTY cleanup and sibling isolation')


def exercise(h, lab, native):
    wait = lab['eventually']
    host = h.env['studio']
    host['PATH'] = '/usr/bin:/bin'
    cli = [str(h.jwm), 'terminal', 'session']
    # The launch path uses package siblings or the user's local installation.
    # An alternate development CLI may have no package siblings.
    local = Path(host['HOME']) / '.local/bin'
    local.mkdir(parents=True)
    for app in lab['APPS']:
        (local / app).symlink_to((h.args.bin_dir / app).resolve(strict=True))
    (local / 'jwm-remote').symlink_to(h.jwm)
    host['PATH'] = str(local) + os.pathsep + host['PATH']

    def run(*cmd):
        result = sp.run([*cli, *cmd, '--json'], cwd=h.path, env=host, stdin=sp.DEVNULL,
                        capture_output=True, timeout=15, text=True)
        assert not result.returncode, (cmd, result.stderr, result.stdout)
        return json.loads(result.stdout)

    def x(*parts):
        proc = sp.run(['xdotool', *parts], env=host, capture_output=True, text=True, timeout=6)
        if proc.returncode and parts[0] != 'search':
            raise RuntimeError(f'xdotool {parts}: {proc.stderr}')
        return proc.stdout.strip()

    h.start('broker', host, *cli, 'serve', '--allow-input')
    if native:
        return native_window(h, wait, run, x)
    receipts = {}
    for app in ('frost', 'ember'):
        h.launch('studio', app)
        receipts[app] = h.path / 'studio' / app / 'received'
        wait(receipts[app].exists, app + ' fixture')
    wait(lambda: len(run('list')['panes']) == 2, 'two source PTYs')
    sources = {p['app']: p['id'] for p in run('list')['panes']}
    assert set(sources) == {'frost', 'ember'}
    # Multiple active shares rule out a successful but accidental auto-join.
    rooms = {app: run('share', pane, '--role', 'edit', '--title', '同名会话')['id']
             for app, pane in sources.items()}

    # Missing display cannot silently launch into the user's desktop.
    headless = {k: v for k, v in host.items() if k not in ('DISPLAY', 'WAYLAND_DISPLAY')}
    fail = sp.run([*cli, 'open', 'Frost', '--to', 'forge,ember', '--json'],
                  env=headless, stdin=sp.DEVNULL, capture_output=True, timeout=8)
    assert fail.returncode
    result = json.loads(fail.stdout)
    assert result['id'] == rooms['frost']
    assert not result['opened'] and {f['app'] for f in result['failed']} == {'forge', 'ember'}

    result = run('open', rooms['frost'][:12], '--to', 'all')
    assert result['id'] == rooms['frost'] and not result['failed'], result
    windows = {record['app']: record['pid'] for record in result['opened']}
    assert len(result['opened']) == 4 and set(windows) == set(lab['APPS']) - {'frost'}
    print('ok  headless rejection and local open --to all skips the source app')

    # The real management process exits and its controlling PTY disappears
    # before the new window needs to send a single key.
    with pexpect.spawn(cli[0], cli[1:] + ['manage', sources['ember']], cwd=str(h.path),
                       env=host, encoding='utf-8', timeout=12) as picker:
        picker.expect_exact('回车返回')
        picker.sendline('Frost')
        picker.expect(r'已启动 frost 镜像窗口 · PID ([0-9]+)')
        windows['frost'] = int(picker.match.group(1))
        picker.expect(pexpect.EOF)
        picker.close()
        assert picker.exitstatus == 0
    assert len(set(windows.values())) == 5
    assert all(os.getsid(pid) == pid for pid in windows.values())

    def members(app):
        return sorted(name for name in run('snapshot', rooms[app])['members'] if name != 'guest')

    wait(lambda: members('frost') == ['Aether', 'Anvil', 'Ember', 'Forge'], 'four Frost mirrors')
    wait(lambda: members('ember') == ['Frost'], 'Frost mirror from the closed picker')
    status = run('status', 'frost')
    assert status['id'] == rooms['frost'] and sorted(status['members']) == members('frost')
    assert status['app'] == 'frost' and 'frame' not in status and status['proposal_count'] == 0
    skipped = run('open', 'frost')
    assert not skipped['opened'] and not skipped['failed'] and len(skipped['skipped']) == 4
    old = wait(lambda: x('search', '--onlyvisible', '--pid', str(windows['ember'])), 'first Ember')
    x('windowraise', old, 'windowfocus', '--sync', old, 'sleep', '0.25', 'key', 'ctrl+q')
    wait(lambda: 'Ember' not in run('status', 'frost')['members'], 'detached Ember mirror')
    repaired = run('open', rooms['frost'], '--to', 'missing')
    assert not repaired['failed'] and not repaired.get('pending'), repaired
    assert set(repaired['skipped']) == {'anvil', 'forge', 'aether'}
    replacement, = repaired['opened']
    assert replacement['app'] == 'ember' and replacement['pid'] != windows['ember']
    windows['ember'] = replacement['pid']
    assert sorted(run('status', 'frost')['members']) == ['Aether', 'Anvil', 'Ember', 'Forge']
    print('ok  metadata only, no duplicate windows and just one missing peer reopened')
    print('ok  two exact room IDs and a mirror that outlives its management tab')

    expected = {name: b'' for name in sources}
    for app, pid in windows.items():
        source = 'ember' if app == 'frost' else 'frost'
        window = wait(lambda: x('search', '--onlyvisible', '--pid', str(pid)), app + ' window')
        x('windowraise', window, 'windowfocus', '--sync', window, 'sleep', '0.25')
        # Enter and leave the participant panel through the native host.
        # A host swallowing Ctrl+O would leak the test string into the PTY.
        x('key', 'ctrl+o', 'sleep', '0.15', 'key', 'Tab', 'sleep', '0.15', 'key', 'ctrl+o')
        x('sleep', '0.15', 'type', 'protected')
        x('key', 'Return', 'sleep', '0.15')
        assert receipts[source].read_bytes() == expected[source], app
        x('key', 'ctrl+o', 'sleep', '0.15', 'key', 'Tab', 'sleep', '0.15', 'key', 'ctrl+o', 'sleep', '0.15')
        x('key', 'ctrl+t')
        wait(lambda: run('snapshot', rooms[source]).get('focus') == {
            'holder': app.title(), 'mine': False
        }, app + ' acquired input focus')
        x('type', '--delay', '25', app)
        x('key', 'Up', 'BackSpace', 'Return')
        expected[source] += app.encode() + b'\x1b[A\x7f\r'
        wait(lambda: receipts[source].read_bytes() == expected[source], app + ' exact key bytes')
        x('key', 'ctrl+t')
        wait(lambda: run('snapshot', rooms[source]).get('focus') is None, app + ' released focus')
        x('key', 'ctrl+q')
        wait(lambda: app.title() not in members(source), app + ' detached')
        for name, file in receipts.items():
            assert file.read_bytes() == expected[name]
        print('ok ', source, '→', app, 'Ctrl+T, keyboard, Up, Backspace, Enter and detach')
    catalog = run('list')
    assert {p['id'] for p in catalog['panes']} == set(sources.values())
    assert {room['id'] for room in catalog['sessions']} == set(rooms.values())
    for sid in rooms.values():
        run('stop', sid)
    assert not run('list')['sessions']
    print('ok  no recursive phone panes, both original PTYs and shares survived detach')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', required=True, type=Path)
    parser.add_argument('--core-dir', type=Path, default=Path(__file__).resolve().parents[2] / 'jterm_core')
    parser.add_argument('--jwm-remote', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--inside', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires assertions')
    lab = runpy.run_path(str(args.core_dir / 'scripts/native-terminal-remote-smoke.py'))
    if not args.inside:
        # Owner-opened windows deliberately outlive their parent. A PID
        # namespace confines windows and any on-demand workspace helpers.
        with tempfile.TemporaryDirectory(prefix='jmo-x-') as tmp:
            return sp.call(['unshare', '--user', '--map-current-user', '--keep-caps',
                            '--net', '--pid', '--fork', '--mount-proc', 'sh', '-ec',
                            'ip link set lo up; xvfb-run -a -s "-screen 0 1650x1050x24 -nolisten tcp" "$@"',
                            'sh', sys.executable, '-Bu', *sys.argv, '--inside'],
                           env=lab['private_env'](Path(tmp)))
    display = int(os.environ['DISPLAY'].split(':')[-1])
    pid = int(Path(f'/tmp/.X{display}-lock').read_text())
    if (Path(f'/proc/{pid}/exe').resolve().name != 'Xvfb'
            or {name for _, name in socket.if_nameindex()} != {'lo'}):
        parser.error('test requires Xvfb and a loopback-only network')
    args.bin_dir = args.bin_dir.resolve()
    args.backend, args.mode, args.netns, args.tabs = 'x11', 'raw', False, False
    for native in ([False, True] if args.native else [False]):
        with tempfile.TemporaryDirectory(prefix='jmo-', dir='/tmp') as tmp, ExitStack() as stack:
            h = lab['Harness'](Path(tmp), args, stack)
            if args.jwm_remote:
                h.jwm = args.jwm_remote.resolve()
            exercise(h, lab, native)
    return 0


if __name__ == '__main__':
    os.umask(0o077)
    sys.exit(main())
