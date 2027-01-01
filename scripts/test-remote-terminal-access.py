#!/usr/bin/env python3
"""Exercise automatic terminal enrollment, restart, lock and revocation.

Uses a private display, loopback relay, a disposable browser and a synthetic
PTY adapter. The test drives service starts itself through a private systemctl
shim. Nothing is installed in the caller's systemd manager or home.
See test-remote-phone-lock.py for dependencies.
"""
import argparse
from functools import partial
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import threading
import time
from io import BytesIO

FIXTURE = runpy.run_path(str(Path(__file__).with_name('test-remote-phone-shared.py')))
wait_for, stop = FIXTURE['wait_for'], FIXTURE['stop']
UNIT = 'jwm-remote-terminals.service'


def install_test_manager(work):
    # Only the test can start a worker. Revocation must also work if the user
    # manager fails to stop the background process during disable.
    ctl = work / 'systemctl'
    ctl.write_text('''#!/bin/sh
set -eu
cd "$HOME"
test "$1" = --user
shift
echo "$*" >> unit-calls
case "$*" in
  "start jwm-remote-terminals.service") touch start-terminals ;;
  "enable jwm-remote-terminals.service"|"enable --now jwm-remote-terminals.service")
    test ! -f fail-enable
    touch enabled ;;
  "disable --now jwm-remote-terminals.service") unlink enabled 2>/dev/null || true ;;
  "show jwm-remote-terminals.service "*)
    if test -f report-inactive; then
      echo ActiveState=inactive
      exit 0
    fi
    echo ActiveState=active
    if test -f enabled && test -f terminal-status; then
      cat terminal-status
    elif test -f enabled; then
      echo 'StatusText=Waiting for terminal browser'
    elif test -f start-terminals && test -f config/systemd/user/jwm-remote-terminals.service; then
      echo 'StatusText=Waiting for a terminal QR scan'
    fi ;;
esac
''')
    ctl.chmod(0o700)


def notifying_worker(access, env, work, cleanup):
    """Capture only this private service's notifications, never the user manager's."""
    endpoint = work / 'test-notify'
    endpoint.unlink(missing_ok=True)
    (work / 'terminal-status').unlink(missing_ok=True)
    notifications = cleanup.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
    notifications.bind(str(endpoint))
    notifications.setblocking(False)
    worker_env = dict(env, NOTIFY_SOCKET=str(endpoint))
    proc = subprocess.Popen([*access, 'run'], env=worker_env, cwd=work,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    proc.notifications = notifications
    cleanup.callback(stop, proc)
    return proc


def next_status(worker):
    try:
        data = worker.notifications.recv(512)
    except BlockingIOError:
        return ''
    assert data.startswith(b'STATUS=') and len(data) < 128
    return data[7:].decode('ascii')


def exercise(*, binary, work, env, cleanup, relay, bookmark, wm, page, phone,
             spawn, cli, scan, start, gui=False, screenshots=None, expire=False, profiles=False, **_):
    origin = bookmark.removesuffix('/connect')
    entry = origin + '/terminal/connect'
    api = phone().request
    locked = work / 'locked'
    private = work / 'config/jwm/remote/terminals/shared-phone'
    settings = private / 'automatic.json'
    paused = private / 'paused.json'
    paired = private / 'paired.json'
    opening = private / 'opening.json'
    unit = work / 'config/systemd/user' / UNIT
    access = [binary, 'terminal', 'access']
    profile = ['--name', 'lab', '--apps', 'all', '--allow-input', '--allow-locked']
    marker = work / 'start-terminals'
    enabled = work / 'enabled'
    calls = work / 'unit-calls'
    writes = []

    install_test_manager(work)

    def invoke(*args, ok=True):
        result = subprocess.run([*access, *args], env=env, cwd=work, text=True,
                                capture_output=True, timeout=12)
        assert (result.returncode == 0) == ok, (args[0], result.stderr)
        assert '#pair=' not in result.stdout + result.stderr
        return result.stdout if ok else result.stderr

    def post(path, body=None, token=None, expected=200):
        headers = {'Origin': origin, 'Content-Type': 'application/json'}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        response = api.post(origin + '/terminal/' + path, headers=headers, data=body)
        assert response.status == expected, (path, response.status, expected)
        if expected == 200:
            return response.json()

    def connect(target, *, allow_input=True):
        with page.expect_response('**/terminal/pair') as response:
            page.goto(target)
        assert response.value.status == 200
        auth = response.value.json()
        assert auth['automatic'] and auth['remembered'] and auth['relayed']
        assert auth['control'] is allow_input
        assert page.url == entry
        page.goto('about:blank')
        return auth['token']

    def run_worker():
        return notifying_worker(access, env, work, cleanup)

    def latest_status(worker):
        return next_status(worker)

    def dialog(controller, title, *keys, capture=None):
        from Xlib import X, display, error
        # WM_NAME is Latin-1. Read the actual UTF-8 title on our private Xvfb.
        connection = display.Display(env['DISPLAY'])
        atom = connection.intern_atom('_NET_WM_NAME')

        def find():
            for item in connection.screen().root.query_tree().children:
                try:
                    name = item.get_full_property(atom, X.AnyPropertyType)
                    if name and name.value == title.encode() and item.get_attributes().map_state == X.IsViewable:
                        return str(item.id)
                except error.BadWindow:
                    continue
        try:
            window = wait_for(title, find, controller, relay, wm)
        finally:
            connection.close()
        if capture and screenshots:
            # Only the settings and confirmation dialogs. Never record the QR.
            from PIL import Image
            screenshots.mkdir(mode=0o700, parents=True, exist_ok=True)
            def painted():
                raw = subprocess.check_output(['import', '-window', window, 'png:-'], env=env, timeout=5)
                img = Image.open(BytesIO(raw)).convert('RGB')
                return raw if img.getcolors(maxcolors=20) is None else None
            (screenshots / (capture + '.png')).write_bytes(wait_for('dialog paint', painted, controller))
        subprocess.run(['xdotool', 'windowfocus', window, 'key', '--clearmodifiers', *keys],
                       env=env, timeout=5, check=True)

    def enroll(*args, from_menu=False, resume=False):
        marker.unlink(missing_ok=True)
        if from_menu:
            controller = spawn(*access, 'manage')
            dialog(controller, '五终端手机远控', 'Return', capture='paused' if resume else 'menu')
            dialog(controller, '确认终端权限', 'Right', 'Return', capture='resume' if resume else 'confirm')
        else:
            controller = spawn(*access, 'resume' if resume else 'enable', *args)
        wait_for('private service start', marker.is_file, controller, relay, wm)
        assert unit.is_file() and unit.stat().st_mode & 0o077 == 0
        lines = unit.read_text()
        assert f'ExecStart="{binary}" terminal access run\n' in lines
        assert '#pair=' not in lines and '--allow-input' not in lines
        return controller, run_worker()

    def check_count(worker, count):
        expected = f'Terminal browser connected | tabs={count}'
        wait_for('private tab count', lambda: latest_status(worker) == expected, worker)
        (work / 'terminal-status').write_text(f'StatusText={expected}\n')
        state = json.loads(invoke('status', '--json'))
        assert state['tab_count'] == count and state['service'] == 'Terminal browser connected'
        label = f'已发现 {count} 个终端标签' if count else '尚未发现终端标签'
        assert label in invoke('status', '--zh')
        assert label in invoke('check', '--zh')

    def send(worker, token, value, *, allow_input=True):
        stream = cleanup.enter_context(socket.socket(socket.AF_UNIX))
        endpoint = work / 'jterm-remote-v1/frost.sock'
        wait_for('worker socket', endpoint.is_socket, worker)
        stream.connect(str(endpoint))
        threading.Thread(target=FIXTURE['adapter'], args=(stream, 'frost', writes, {'frost': 0}),
                         daemon=True).start()

        def catalog():
            machines = post('list', token=token)['machines']
            assert len(machines) == 1 and machines[0]['id'] == profile[1]
            return machines[0]['panes']

        pane, = wait_for('local test PTY', catalog, worker)
        assert pane['writable'] is allow_input
        target = dict(machine=profile[1], pane=pane['id'], view=10)
        frame = post('frame', target, token)['frame']
        assert frame['writable'] is allow_input
        body = dict(**target, seq=1, generation=frame['generation'],
                    input=dict(kind='text', text=value, submit=True))
        if not allow_input:
            before = list(writes)
            post('input', body, token, 403)
            assert writes == before
            return
        assert post('input', body, token)['status'] == 'accepted'
        post('input', body, token, 409)

    def available():
        try:
            return api.get(entry, timeout=1200).status == 200
        except Exception:
            return False

    def failed_startup(*args):
        # A valid scan with an unavailable login manager must not report a
        # working session, replace a retained pairing or leave a grant behind.
        original = paired.read_bytes() if paired.exists() else None
        fail = work / 'fail-enable'
        fail.touch()
        invitation = work / 'test-invitation'
        controller, daemon = enroll(*args, '--pair-file', invitation)
        wait_for('setup invitation', invitation.is_file, controller, daemon)
        wait_for('temporary terminal endpoint', available, daemon)
        target = json.loads(invitation.read_text())['url']
        invitation.unlink()
        with page.expect_response('**/terminal/pair') as response:
            page.goto(target)
        assert response.value.status == 503
        page.goto('about:blank')
        assert controller.wait(timeout=12) != 0
        daemon.wait(timeout=12)
        fail.unlink()
        assert not any(p.exists() for p in (unit, enabled, settings))
        assert (paired.read_bytes() if paired.exists() else None) == original
        assert api.get(entry).status == 404

    assert 'off' in invoke('status')
    invoke('run')
    invoke('open', 'on', ok=False)
    assert not opening.exists()
    invoke('enable', *profile, ok=False)
    assert not unit.exists() and not settings.exists()
    cli('enable', 'office', '--allow-input')
    desktop = start(b'Waiting for phone')
    assert api.get(entry).status == 404
    assert entry in invoke('status')
    off = json.loads(invoke('status', '--json'))
    assert off['bookmark'] == entry and off['endpoint_ready'] and not off['profile']
    assert not off['pairing_saved'] and len(off['certificate_sha256']) == 64
    chinese = invoke('status', '--zh')
    assert '尚未配对' in chinese and entry in chinese
    assert '扫码配对' in invoke('check', '--zh', ok=False)
    invoke('resume', ok=False)
    assert not unit.exists() and not settings.exists()

    unit.write_text('# private customization\n')
    unit.chmod(0o600)
    assert 'Custom terminal service' in invoke('enable', *profile, ok=False)
    assert unit.read_text() == '# private customization\n'
    unit.unlink()
    existing = work / 'occupied.json'
    existing.write_text('unchanged')
    controller, daemon = enroll(*profile, '--pair-file', existing)
    assert controller.wait(timeout=12) != 0
    daemon.wait(timeout=12)
    assert existing.read_text() == 'unchanged'
    assert not any(p.exists() for p in (unit, settings, paired, enabled))
    print('No automatic invitation at login, no replacement of custom settings or files', flush=True)
    failed_startup(*profile)

    if gui:
        profile[1] = 'office'
        cancelled = spawn(*access, 'manage')
        dialog(cancelled, '五终端手机远控', 'Return')
        dialog(cancelled, '确认终端权限', 'Escape')
        assert cancelled.wait(timeout=10) == 0 and not unit.exists()
        # A desktop viewer must never see a separate terminal invitation.
        # Refuse the new window without interrupting the existing viewer.
        page.goto(bookmark)
        page.wait_for_selector('body[data-state="connected"]')
        denied, pending = enroll(from_menu=True)
        dialog(denied, '请先断开远程桌面', 'Return', capture='busy-screen')
        assert denied.wait(timeout=10) == 0
        pending.wait(timeout=10)
        assert not any(p.exists() for p in (unit, settings, paired, enabled, paused))
        assert page.locator('body').get_attribute('data-state') == 'connected'
        assert api.get(entry).status == 404
        page.click('#disconnect')
        page.goto('about:blank')
        print('Active desktop stayed connected, invitation withheld, terminal access remained off', flush=True)
        cancelled, pending = enroll(from_menu=True)
        wait_for('QR ready to cancel', available, pending)
        dialog(cancelled, 'JTerm Remote', 'Escape')
        assert cancelled.wait(timeout=10) == 0
        pending.wait(timeout=10)
        assert not any(p.exists() for p in (unit, settings, paired, enabled, paused))
        assert api.get(entry).status == 404
        print('Closing the QR left no authorization, unit, or error dialog', flush=True)
        if expire:
            delayed, pending = enroll(from_menu=True)
            wait_for('waiting QR', available, pending)
            then = time.monotonic()
            pending.wait(timeout=134)
            duration = time.monotonic() - then
            assert 116 < duration < 132, duration
            dialog(delayed, '二维码已过期', 'Return', capture='expired')
            assert delayed.wait(timeout=10) == 0
            assert not any(p.exists() for p in (unit, settings, paired, enabled, paused))
            assert api.get(entry).status == 404
            print(f'Unscanned QR expired after {duration:.1f} s without a grant or startup', flush=True)
    controller, daemon = enroll(*profile, from_menu=gui)
    qr = wait_for('private terminal QR', lambda: scan('JTerm Remote'), controller, daemon)
    assert qr.startswith(entry + '#pair=')
    wait_for('temporary terminal endpoint', available, daemon)
    assert '正在等待手机扫码' in invoke('status', '--zh')
    challenge = post('challenge')
    assert challenge['qr_only'] and not challenge['enrolled']
    post('pair', {'pin': '00000000'}, expected=403)
    assert not enabled.exists() and not settings.exists() and not paired.exists()
    token = connect(qr)
    if gui:
        dialog(controller, '已开启终端远控', 'Return', capture='active')
    assert controller.wait(timeout=12) == 0 and enabled.exists()
    assert settings.stat().st_mode & 0o077 == paired.stat().st_mode & 0o077 == 0
    assert qr.partition('#')[2] not in settings.read_text() + unit.read_text() + calls.read_text()
    original = paired.read_bytes()
    check_count(daemon, 0)
    assert entry in invoke('status')
    chinese = invoke('status', '--zh')
    assert 'Anvil、Forge、Ember、Frost、Aether' in chinese and '锁屏时可用' in chinese
    assert entry in chinese
    state = json.loads(invoke('status', '--json'))
    assert state['profile']['input'] and state['profile']['locked'] and state['pairing_saved']
    assert state['profile']['name'] == profile[1] and len(state['profile']['apps']) == 5
    assert state['bookmark'] == entry and state['certificate_sha256'] == off['certificate_sha256']
    assert 'binding' not in state and 'ticket' not in state
    # Checking fetches public page resources. It cannot consume the browser
    # login, generate an invitation or touch the terminal.
    before = settings.read_bytes()
    check = invoke('check', '--zh')
    assert entry in check and '证书一致' in check and '锁屏时可用' in check
    assert '入口页、样式和脚本' in check
    assert 'Verified the terminal page' in invoke('check')
    # A reachable public page alone is no proof that the automatic service
    # is still alive. A temporary share could be serving the same assets.
    inactive_marker = work / 'report-inactive'
    inactive_marker.touch()
    try:
        assert '尚未确认终端服务' in invoke('check', '--zh', ok=False)
    finally:
        inactive_marker.unlink()
    if gui:
        checker = spawn(*access, 'manage')
        dialog(checker, '五终端手机远控', 'Down', 'Return', capture='controls')
        dialog(checker, '公网入口可用', 'Return', capture='check')
        assert checker.wait(timeout=10) == 0
    assert settings.read_bytes() == before and paired.read_bytes() == original and not writes
    print('Public bookmark self-check verified TLS, HTML, CSS and JavaScript without a new login', flush=True)
    assert 'already enabled' in invoke('enable', *profile)
    invoke('resume', ok=False)
    invoke('enable', '--apps', 'frost', ok=False)
    send(daemon, token, 'first')
    check_count(daemon, 1)
    print('Local status and relay check distinguish zero and one registered tab without labels', flush=True)
    print('Private GUI scan, QR-only approval, exact app scope and one input passed', flush=True)

    assert 'opening' not in state and not opening.exists()
    if gui:
        manager = spawn(*access, 'manage')
        dialog(manager, '五终端手机远控', 'Down', 'Down', 'Return')
        dialog(manager, '允许手机新建窗口和标签', 'Right', 'Return')
        dialog(manager, '已更新新建权限', 'Return', capture='open-enabled')
        assert manager.wait(timeout=10) == 0
    else:
        invoke('open', 'on')
    assert opening.stat().st_mode & 0o077 == 0
    assert json.loads(invoke('status', '--json'))['opening']
    assert settings.read_bytes() == before and paired.read_bytes() == original
    invoke('open', 'off')
    assert not opening.exists() and not json.loads(invoke('status', '--json')).get('opening')
    invoke('open', 'on')
    assert daemon.poll() is None
    print('Open grant changed in place, paired identity and permissions preserved', flush=True)

    locked.touch()
    assert desktop.wait(timeout=12) != 0
    desktop = start(b'Locked')
    assert api.get(bookmark).status == 404
    # Terminal and desktop services may start in either order at login.
    stop(daemon)
    assert '入口尚未就绪' in invoke('check', '--zh', ok=False)
    daemon = run_worker()
    wait_for('terminal restart under lock', available, daemon)
    assert '证书一致' in invoke('check', '--zh')
    post('list', token=token, expected=401)
    token = connect(entry)
    send(daemon, token, 'locked')
    assert locked.exists() and paired.read_bytes() == original
    assert api.get(bookmark).status == 404
    locked.unlink()
    assert desktop.wait(timeout=12) != 0
    desktop = start(b'Waiting for phone')
    assert [item['text'] for _, item in writes] == ['first', 'locked']
    print('Locked restart used the saved browser, with no desktop or duplicate input', flush=True)

    if gui:
        manager = spawn(*access, 'manage')
        dialog(manager, '五终端手机远控', 'Down', 'Down', 'Down', 'Return')
        dialog(manager, '暂停远控', 'Right', 'Return')
        assert manager.wait(timeout=10) == 0
    else:
        invoke('disable')
    daemon.wait(timeout=10)
    assert not any(p.exists() for p in (unit, enabled, settings))
    assert paired.read_bytes() == original and api.get(entry).status == 404
    assert '已暂停，保留配对' in invoke('status', '--zh')
    assert 'jterm-phone resume' in invoke('status', '--zh')
    assert '已暂停' in invoke('check', '--zh', ok=False)
    inactive = json.loads(invoke('status', '--json'))
    assert not inactive['profile'] and inactive['paused_profile'] == state['profile']
    assert inactive['opening']
    invoke('open', 'on', ok=False)
    assert paused.stat().st_mode & 0o077 == 0
    retained = paused.read_bytes()
    invoke('disable')
    invoke('run')
    assert paused.read_bytes() == retained and not unit.exists()
    assert not settings.exists() and api.get(entry).status == 404
    locked.touch()
    assert desktop.wait(timeout=12) != 0
    # While paused there is no approved worker to reserve a locked route.
    desktop = start(b'Waiting for unlocked JWM desktop')
    invoke('resume', ok=False)
    assert not unit.exists() and not settings.exists()
    stop(desktop)
    locked.unlink()
    desktop = start(b'Waiting for phone')
    stale = json.loads(retained)
    stale['profile']['locked'] = False
    paused.write_text(json.dumps(stale))
    invoke('resume', ok=False)
    assert not unit.exists() and 'paused_profile' not in json.loads(invoke('status', '--json'))
    paused.write_bytes(retained)
    controller, daemon = enroll('--apps', 'frost', '--pair-file', existing)
    assert controller.wait(timeout=12) != 0
    daemon.wait(timeout=12)
    assert not settings.exists() and paired.read_bytes() == original
    failed_startup('--name', profile[1], '--apps', 'frost', '--allow-input')
    assert paused.read_bytes() == retained
    print('Startup failure before first use and after a scope change kept prior state', flush=True)

    controller, daemon = enroll(from_menu=gui, resume=True)
    if gui:
        dialog(controller, '已开启终端远控', 'Return')
    assert controller.wait(timeout=12) == 0 and enabled.exists()
    wait_for('reactivated terminal endpoint', available, daemon)
    assert json.loads(invoke('status', '--json'))['opening']
    assert not paused.exists() and json.loads(invoke('status', '--json'))['profile'] == state['profile']
    assert paired.read_bytes() == original
    print('Explicit resume restored only the original apps, input and lock permissions without a QR', flush=True)
    token = connect(entry)
    send(daemon, token, 'again')
    post('disconnect', token=token, expected=204)
    if gui:
        manager = spawn(*access, 'manage')
        dialog(manager, '五终端手机远控', 'End', 'Return')
        dialog(manager, '撤销手机配对', 'Right', 'Return')
        assert manager.wait(timeout=10) == 0
    else:
        invoke('forget')
    daemon.wait(timeout=10)
    assert not any(p.exists() for p in (unit, enabled, paired, settings, paused, opening))
    invoke('resume', ok=False)
    assert api.get(entry).status == 404
    if profiles:
        # A custom name and a single app must survive pause and resume. The
        # local UI must not silently expand a saved selection to all apps.
        for control, while_locked in [(False, False), (False, True), (True, False), (True, True)]:
            profile[1] = 'subset'
            flags = ['--name', profile[1], '--apps', 'frost']
            if control:
                flags.append('--allow-input')
            if while_locked:
                flags.append('--allow-locked')
            invitation = work / 'single-invitation'
            controller, daemon = enroll(*flags, '--pair-file', invitation)
            wait_for('private one-app invitation', invitation.is_file, controller, daemon)
            wait_for('one-app route', available, daemon)
            token = connect(json.loads(invitation.read_text())['url'], allow_input=control)
            invitation.unlink()
            assert controller.wait(timeout=12) == 0
            single = json.loads(invoke('status', '--json'))['profile']
            assert single == dict(name='subset', apps=['frost'], input=control, locked=while_locked)
            assert not (work / 'jterm-remote-v1/forge.sock').exists()
            first = paired.read_bytes()
            send(daemon, token, 'subset', allow_input=control)
            invoke('disable')
            daemon.wait(timeout=10)
            assert paired.read_bytes() == first
            assert json.loads(invoke('status', '--json'))['paused_profile'] == single
            controller, daemon = enroll(from_menu=gui, resume=True)
            if gui:
                dialog(controller, '已开启终端远控', 'Return')
            assert controller.wait(timeout=12) == 0
            wait_for('resumed one-app route', available, daemon)
            assert json.loads(invoke('status', '--json'))['profile'] == single
            assert paired.read_bytes() == first and not paused.exists()
            assert not (work / 'jterm-remote-v1/forge.sock').exists()
            locked.touch()
            assert desktop.wait(timeout=12) != 0
            if while_locked:
                desktop = start(b'Locked')
                assert api.get(bookmark).status == 404
                token = connect(entry, allow_input=control)
                send(daemon, token, 'subset-locked', allow_input=control)
                assert locked.exists()
                locked.unlink()
                assert desktop.wait(timeout=12) != 0
            else:
                desktop = start(b'Waiting for unlocked JWM desktop')
                assert not available()
                stop(desktop)
                locked.unlink()
            desktop = start(b'Waiting for phone')
            if not while_locked:
                token = connect(entry, allow_input=control)
                send(daemon, token, 'subset-unlocked', allow_input=control)
            invoke('disable')
            daemon.wait(timeout=10)
            assert paused.exists()
            invoke('forget')
            assert not any(p.exists() for p in (unit, enabled, paired, settings, paused, opening))
            print(f'Only Frost, input={control}, locked={while_locked}, browser and exact permissions retained', flush=True)

    with page.expect_response(origin + '/pair') as response:
        page.goto(bookmark)
    assert response.value.status == 200
    page.wait_for_selector('body[data-state="connected"]')
    page.click('#disconnect')
    page.goto('about:blank')
    print('Disable retained pairing, scope change required approval, Forget preserved desktop', flush=True)
    cli('disable')
    desktop.wait(timeout=10)


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--gui', action='store_true', help='drive the native Chinese access menu')
    parser.add_argument('--expire', action='store_true', help='also wait two real minutes for an unused GUI QR to expire')
    parser.add_argument('--profiles', action='store_true', help='verify all four input/lock combinations with only Frost')
    parser.add_argument('--screenshots', type=Path, help='save settings dialogs, never invitations')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    with tempfile.TemporaryDirectory(prefix='jta-', dir='/tmp') as root:
        test = partial(exercise, gui=args.gui or args.expire, screenshots=args.screenshots,
                       expire=args.expire, profiles=args.profiles)
        FIXTURE['LOCK']['run'](args.binary.resolve(), Path(root), None, terminal_test=test)
