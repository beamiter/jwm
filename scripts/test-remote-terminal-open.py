#!/usr/bin/env python3
"""Exercise the phone's New window / New tab flows with real Linux apps.

Use the dependencies of test-remote-terminal-pty.py. Run with --bin-dir DIR
containing jwm-remote and the five apps, including aether-terminal-host.
Pass --matrix for all six modes in both positions (requires jsh in PATH).
The test isolates the PID and network namespaces and uses a private Xvfb,
a loopback relay and two CLI fixtures. No agent account or real login is used.
Pass --jwm PATH --lock to exercise a private XCB lock. No unlocking or PAM.
"""
import argparse
from functools import partial
import json
import os
from pathlib import Path
import runpy
import signal
import socket
import subprocess as sp
import tempfile
import sys
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
APPS = ('anvil', 'forge', 'ember', 'frost', 'aether')
MODES = ('shell', 'codex', 'agy', 'block', 'unified', 'chat')
PROJECT = '项目 A 空 格'
LIB = runpy.run_path(str(HERE / 'test-remote-terminal-access.py'))


def configure(work, env):
    env.update(SHELL='/bin/bash', LANG='C.UTF-8', TERM='xterm-256color',
               XDG_DATA_HOME=str(work / 'data'), GTK_A11Y='none', GTK_USE_PORTAL='0',
               WINIT_UNIX_BACKEND='x11', JTERM_WORKSPACE_STATE_DIR=str(work / 'workspace'),
               LIBGL_ALWAYS_SOFTWARE='1', LP_NUM_THREADS='2', GSK_RENDERER='cairo',
               GSETTINGS_BACKEND='memory', WEBKIT_DISABLE_DMABUF_RENDERER='1')
    (work / PROJECT).mkdir()
    (work / 'startup').touch()
    for path in ('.bashrc', '.bash_profile'):
        (work / path).write_text(
            'unset HISTFILE\nif [[ -f "$HOME/once" ]]; then rm -f "$HOME/once"; '
            f'cd "$HOME/{PROJECT}"; fi\n'
            'PS1="READY-SHELL> "\nprintf "shell %s %s\\n" "$$" "$PWD" >> "$HOME/startup"\n')
    for name in ('codex', 'agy'):
        fixture = work / name
        fixture.write_text(
            '#!/bin/bash\nif [[ "$1" == "--version" ]]; then echo "test 1.0"; exit; fi\n'
            f'printf "{name} %s %s\\n" "$$" "$PWD" >> "$HOME/startup"\n'
            f'printf "READY-{name}> \\n"\nwhile read -r line; do echo "got $line"; done\n')
        fixture.chmod(0o775 if name == 'codex' else 0o700)
    for app in APPS:
        conf = Path(env['XDG_CONFIG_HOME']) / app
        conf.mkdir(exist_ok=True, parents=True)
        (conf / 'config.toml').write_text(
            'shell = "/bin/bash"\nterminal_mode = "vte"\njsh_update_check = "never"\n'
            'restore_session = false\nshow_welcome_on_startup = false\nagent_workspace_enabled = false\n'
            'ascii_organism_enabled = false\neva_companion_enabled = false\nfont = "DejaVu Sans Mono 11"\n')
        if app == 'aether':
            (conf / 'appearance.json').write_text(json.dumps({
                'theme': 'aether-default', 'preferences': {'shared_eva': False, 'local_shell': '/bin/bash'}}))


def exercise(*, binary, work, env, cleanup, relay, bookmark, wm, page, phone, spawn, cli, start, options, **_):
    wait = LIB['wait_for']
    assert urlsplit(bookmark).hostname == '127.0.0.1' and Path(env['XDG_RUNTIME_DIR']) == work
    entry = bookmark.removesuffix('/connect') + '/terminal/connect'
    api = phone().request
    errors, opens, writes = [], [], []
    page.on('pageerror', lambda e: errors.append(e.name))
    page.on('request', lambda r: opens.append(r.post_data_json) if r.url.endswith('/terminal/open') else
            writes.append(r.method) if r.url.endswith('/terminal/input') else None)
    if options.jwm:
        wm = LIB['FIXTURE']['LOCK']['start_native_wm'](work, options.jwm.resolve(), env, spawn, wm)
    configure(work, env)
    # Never autostart an ambient desktop service or a WebKit document
    # portal. Only the test window processes share this private bus.
    bus = work / 'bus'
    address = 'unix:path=' + str(bus)
    conf = work / 'bus.conf'
    conf.write_text('<busconfig><type>session</type><listen>' + address +
                    '</listen><policy context="default"><allow send_destination="*"/>'
                    '<allow receive_sender="*"/><allow own="*"/></policy></busconfig>')
    dbus = spawn('dbus-daemon', '--nofork', '--nopidfile', '--config-file=' + str(conf))
    wait('private D-Bus', bus.is_socket, dbus)
    env['PATH'] = str(work) + os.pathsep + str(binary.parent) + os.pathsep + env['PATH']
    env['DBUS_SESSION_BUS_ADDRESS'] = address
    LIB['install_test_manager'](work)
    cli('enable', 'office', '--allow-input')
    desktop = start(b'Waiting for phone')
    invite = work / 'invitation'
    profile = ['--name', 'studio', '--apps', 'all', '--allow-input', '--allow-locked']
    daemon = spawn(binary, 'terminal', 'serve', *profile, '--via-phone', '--remember', '--allow-open',
                   '--pair-file', invite)
    wait('invitation', invite.is_file, daemon, wm)
    wait('private bookmark', lambda: api.get(entry).status == 200, daemon, desktop)
    target = json.loads(invite.read_text())['url']
    invite.unlink()
    assert target.partition('#')[0] == entry
    with page.expect_response('**/terminal/pair') as response:
        page.goto(target)
    assert response.value.status == 200 and page.url == entry
    page.wait_for_selector('.machine.online')
    assert page.locator('.session').count() == 0

    page.wait_for_selector('.new-terminal')
    if options.lock:
        if options.jwm:
            LIB['FIXTURE']['LOCK']['private_wm_request'](work, wm, lock=True)
        else:
            (work / 'locked').touch()
        assert desktop.wait(timeout=12) != 0
        desktop = start(b'Locked')
        assert api.get(bookmark).status == 404 and daemon.poll() is None
        assert api.get(entry).status == 200
        page.reload()
        page.wait_for_selector('.new-terminal')
    print('ok  empty catalog, explicit open grant and private relay', flush=True)
    records = work / 'startup'
    identities, integrated_children = set(), set()

    def create(app, mode, source=None, *, shortcut=False):
        tab = source is not None
        kind = 'tab' if tab else 'window'
        if shortcut:
            page.tap('#new-pane')
            assert page.input_value('#open-source') == source[0]
            assert page.get_attribute('.open-kinds [value="tab"]', 'aria-pressed') == 'true'
            assert page.get_attribute(f'.open-apps [value="{app}"]', 'aria-pressed') == 'true'
        else:
            if not page.is_visible('.new-terminal'):
                page.tap('#back')
            page.tap('.new-terminal')
            page.tap(f'.open-kinds [value="{kind}"]')
            page.tap(f'.open-apps [value="{app}"]')
            if tab:
                page.select_option('#open-source', source[0])
        page.tap(f'.open-profiles [value="{mode}"]')
        before, count = len(records.read_text()), len(opens)
        with page.expect_response('**/terminal/open') as sent:
            page.tap('#open-confirm')
        assert sent.value.status == 200, sent.value.status
        reply = sent.value.json()
        assert len(opens) == count + 1 and not writes
        packet = opens[-1]
        assert packet['target'] == ({'kind':kind, 'pane':source[0]} if tab else {'kind':kind, 'app':app})
        assert packet['start'] == mode and packet['machine'] == 'studio'
        assert reply['status'] == ('opened' if tab else 'started'), (app, kind, mode, reply['status'])
        page.wait_for_selector('.open-panel', state='detached')
        page.wait_for_selector('#live[data-state="ok"]')
        page.wait_for_selector('#arm')
        current = page.locator('.session[aria-current="true"]')
        pane, title = current.get_attribute('data-pane'), current.get_attribute('title')
        pid = source[1] if tab else reply['pid']
        assert pane not in identities and f'PID {pid}' in title and app in title.lower()
        identities.add(pane)
        if tab:
            assert pane == reply['pane']
        else:
            assert reply['app'] == app and f'{app.capitalize()} #1' in title
        assert Path(f'/proc/{pid}/exe').resolve() == (binary.parent / app).resolve()
        expected = mode if mode in ('codex', 'agy') else 'shell'
        if app == 'aether' and mode in ('block', 'unified', 'chat'):
            # jsh is the integrated program. Its child shell is not the CLI.
            def integrated():
                for path in Path(f'/proc/{pid}/task').glob('*/children'):
                    for child in path.read_text().split():
                        proc = Path('/proc', child)
                        if child not in integrated_children and (proc / 'exe').resolve().name == 'jsh':
                            if (proc / 'cwd').resolve() == (work / PROJECT if tab else work):
                                integrated_children.add(child)
                                return True
            wait('jsh directory', integrated, daemon)
        else:
            wait('shell startup', lambda: len(records.read_text()) > before, daemon)
            rows = records.read_text()[before:].strip().splitlines()
            markers = [row.split(' ', 2) for row in rows]
            expected_cwd = work / PROJECT if tab or mode == 'shell' else work
            assert any(key == expected and cwd == str(expected_cwd) for key, _, cwd in markers), (app, mode, markers)
            if mode in ('codex', 'agy'):
                page.wait_for_function('m => document.querySelector("#rows").textContent.includes("READY-"+m)', arg=mode)
        assert not errors and not writes
        print('ok ', app, kind, mode, 'PID', pid, flush=True)
        return pane, pid

    for app in options.apps:
        (work / 'once').touch()
        shell = create(app, 'shell')
        # Use the current pane shortcut, then return to the original
        # (parked) shell from the list. Also open from both CLI programs.
        create(app, 'shell' if options.matrix else 'agy', shell, shortcut=True)
        active = create(app, 'codex', shell)
        if options.matrix:
            for mode in MODES[2:]:
                active = create(app, mode, active, shortcut=True)
            for mode in MODES[1:]:
                launched, pid = create(app, mode)
                page.tap('#back')
                os.kill(pid, signal.SIGTERM)
                page.wait_for_selector(f'.session[data-pane="{launched}"]', state='detached')
        if page.is_visible('#back'):
            page.tap('#back')
        os.kill(shell[1], signal.SIGTERM)
        page.wait_for_selector(f'.session[data-pane="{shell[0]}"]', state='detached')
    assert len(identities) == len(opens) and not writes and not errors
    if options.lock:
        assert api.get(bookmark).status == 404
        if options.jwm:
            state = LIB['FIXTURE']['LOCK']['private_wm_request'](work, wm)
            assert state['active'] and state['kind'] == 'lock_screen'
    print('ok ', len(identities), 'unique panes, original sessions received no input', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--apps', nargs='+', choices=APPS, default=APPS)
    parser.add_argument('--matrix', action='store_true')
    parser.add_argument('--lock', action='store_true')
    parser.add_argument('--jwm', type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    if os.getpid() != 1:
        os.execvp('unshare', ['unshare', '--user', '--map-current-user', '--keep-caps',
                              '--net', '--pid', '--fork', '--mount-proc', 'sh', '-ec',
                              'ip link set lo up; exec "$@"', 'sh', sys.executable, '-Bu', *sys.argv])
    if {name for _, name in socket.if_nameindex()} != {'lo'}:
        parser.error('tests require a private loopback-only network')
    with tempfile.TemporaryDirectory(prefix='jto-', dir='/tmp') as tmp:
        LIB['FIXTURE']['LOCK']['run'](args.bin_dir.resolve() / 'jwm-remote', Path(tmp), None,
            terminal_test=partial(exercise, options=args),
            relay_binary=args.relay_binary.resolve() if args.relay_binary else None,
            geometry='2048x1280x24')


if __name__ == '__main__':
    os.umask(0o077)
    main()
