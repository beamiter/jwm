#!/usr/bin/env python3
"""Real QR, relay and persistent browser test on two private Xvfb desktops.

Requires ImageMagick, xdotool, xrandr, xclip, openssl, Python playwright, pillow and zxing-cpp.
Use playwright install chromium or set CHROMIUM_PATH. No real profile is used.
"""
import argparse
import base64
from contextlib import ExitStack
import hashlib
from io import BytesIO
import json
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess
import tempfile

from PIL import Image
from playwright.sync_api import sync_playwright
import zxingcpp

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-phone.py')))
launch, stop, wait_for = (helpers[k] for k in ('launch', 'stop', 'wait_for'))


def run(binary, work, relay_binary, jwm):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'XAUTHORITY',
                        'DBUS_SESSION_BUS_ADDRESS', 'SESSION_MANAGER')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_SESSION_TYPE='x11',
               XDG_CONFIG_HOME=str(work / 'config'), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'))
    with ExitStack() as cleanup:
        def spawn(name, args, environment=env, executable=binary):
            log = cleanup.enter_context((work / name).open('ab'))
            proc = subprocess.Popen([executable, *args], env=environment, stdin=subprocess.DEVNULL,
                                    stdout=log, stderr=subprocess.STDOUT)
            cleanup.callback(stop, proc)
            return proc

        remote = work / 'config' / 'jwm' / 'remote'
        remote.mkdir(parents=True, mode=0o700)
        key = remote / 'relay.key'
        subprocess.run([binary, 'keygen', '--output', key], check=True, env=env, capture_output=True)
        args = ['relay', '--listen', '127.0.0.1:0', '--relay-key-file', key]
        for name in ('office', 'home'):
            args.extend(['--phone-id', name, '--phone-listen', '127.0.0.1:0'])
        relay = spawn('relay', args, executable=relay_binary)
        endpoint = wait_for('private relay', lambda: re.search(
            r'relay listening on (127\.0\.0\.1:\d+)', (work / 'relay').read_text()), relay)[1]
        displays, servers = {}, {}
        for name in ('office', 'home'):
            # The office desktop must exceed the overview limit. Its two
            # monitors still have the same normalized positions in both views.
            width, height = (1280, 1600) if name == 'office' else (640, 800)
            server, display = launch(geometry=f'{width * 2}x{height}x24')
            cleanup.callback(stop, server)
            servers[name] = server
            displays[name] = env | {'DISPLAY': display}
            for label, x, output in [('LEFT', 0, 'screen'), ('RIGHT', width, 'none')]:
                assert server.poll() is None
                subprocess.run(['xrandr', '--setmonitor', label, f'{width}/170x{height}/210+{x}+0', output],
                               env=displays[name], timeout=5, check=True, capture_output=True)

        def share(name, control=False):
            args = ['phone', '--remember', '--gui', '--relay', name + '@' + endpoint,
                    '--relay-key-file', key]
            if control:
                args.append('--allow-input')
            if name == 'home':
                args.extend(['--monitor', 'LEFT'])
            return spawn(name, args, displays[name])

        def reopen(name, control):
            # The shortcut must honor the original route, require a local
            # permission choice and keep a view-only phone view-only.
            proc = spawn(name, ['pick'], displays[name])

            def xdo(*args):
                assert servers[name].poll() is None
                return subprocess.run(['xdotool', *args], env=displays[name], timeout=5,
                                      capture_output=True, text=True)

            def dialog(title):
                wait_for(title, lambda: xdo('search', '--onlyvisible', '--name',
                                            f'^{title}$').returncode == 0, proc, servers[name])

            dialog('Remote Control')
            xdo('type', 'phone').check_returncode()
            xdo('key', 'Return').check_returncode()
            dialog('Phone connection')
            if name == 'office':
                # "home" is already in use. Only the chosen, still idle
                # office route can pass this test.
                xdo('type', 'test phone relay').check_returncode()
                xdo('key', 'Return').check_returncode()
                dialog('Select phone relay')
                xdo('type', name).check_returncode()
                xdo('key', 'Return').check_returncode()
                for title in ('Relay key file', 'Public host for the phone', 'Phone relay test passed'):
                    dialog(title)
                    xdo('key', 'Return').check_returncode()
                dialog('Remote Control')
                xdo('key', 'ctrl+p').check_returncode()
                dialog('Phone connection')
            xdo('type', 'reopen ' + name).check_returncode()
            xdo('key', 'Return').check_returncode()
            dialog('Phone permissions')
            assert xdo('search', '--onlyvisible', '--name', '^Share with phone$').returncode != 0
            if control:
                xdo('key', 'Down').check_returncode()
            xdo('key', 'Return').check_returncode()
            dialog('Share with phone')
            return proc

        def scan(name, process, title='Share with phone'):
            def decode():
                display = displays[name]
                window = subprocess.run(['xdotool', 'search', '--onlyvisible', '--name',
                                         f'^{title}$'], env=display, capture_output=True)
                if window.returncode:
                    return None
                raw = subprocess.check_output(['import', '-window', window.stdout.strip(), 'png:-'],
                                              env=display, timeout=5)
                code = zxingcpp.read_barcode(Image.open(BytesIO(raw)).convert('RGB'))
                return code.text if code else None
            url = wait_for('decodable invitation', decode, process, relay)
            assert re.fullmatch(r'https://127\.0\.0\.1:\d+/connect#pair=[0-9a-f]{64}', url)
            assert url.partition('#')[2] not in (work / name).read_text()
            return url

        home, office = share('home'), share('office', True)
        url = scan('office', office)
        other = scan('home', home)
        bookmark = url.partition('#')[0]
        assert bookmark != other.partition('#')[0]
        browser = cleanup.enter_context(sync_playwright()).chromium

        # Service worker scripts need a trusted origin. Pin only these two
        # freshly generated loopback test certificates in the test browser.
        public_keys = []
        for path in (remote / 'phones').glob('*/tls-*.json'):
            certificate = bytes(json.loads(path.read_text())['certificate'])
            pem = subprocess.run(['openssl', 'x509', '-inform', 'DER', '-pubkey', '-noout'],
                                 input=certificate, check=True, capture_output=True).stdout
            spki = subprocess.run(['openssl', 'pkey', '-pubin', '-outform', 'DER'],
                                  input=pem, check=True, capture_output=True).stdout
            public_keys.append(base64.b64encode(hashlib.sha256(spki).digest()).decode('ascii'))
        assert len(public_keys) == 2

        def phone(profile):
            context = browser.launch_persistent_context(
                work / profile, executable_path=os.getenv('CHROMIUM_PATH'),
                args=['--ignore-certificate-errors-spki-list=' + ','.join(public_keys)],
                is_mobile=True, has_touch=True, viewport={'width': 390, 'height': 820})
            cleanup.callback(context.close)
            context.set_default_timeout(10000)
            return context

        def connected(page, name, mode):
            page.wait_for_selector(f'body[data-state="connected"][data-mode="{mode}"]')
            assert page.title().startswith(name + ' ·')
            assert '#' not in page.url and '?' not in page.url
            if name == 'home':
                assert page.is_hidden('#display-picker')
                assert page.locator('#display option').count() == 0
                assert page.inner_text('#resolution') == '640 × 800'
            else:
                page.wait_for_selector('#display-picker')
                labels = page.locator('#display option').all_text_contents()
                assert len(labels) == 3 and 'LEFT' in labels[1] and 'RIGHT' in labels[2]
            assert page.evaluate('localStorage.length + sessionStorage.length') == 0
            assert page.evaluate('''() => new Promise((resolve, reject) => {
                const request = indexedDB.open('jwm-phone-v1');
                request.onerror = () => reject(new Error('pairing store unavailable'));
                request.onsuccess = () => {
                    const db = request.result;
                    const keys = db.transaction('machines').objectStore('machines').getAll();
                    keys.onsuccess = () => resolve(keys.result.length === 1 &&
                        keys.result[0].key.type === 'private' && !keys.result[0].key.extractable);
                    db.close();
                };
            })''')

        def resolution(page, width, height):
            page.wait_for_function("""([w, h]) => {
                const image = document.getElementById('screen');
                return image.complete && image.naturalWidth === w && image.naturalHeight === h;
            }""", arg=[width, height])

        def display(page, value):
            page.select_option('#display', value)
            page.wait_for_selector('body[data-state="connected"] #display:enabled')
            assert page.input_value('#display') == value
            if value != 'all':
                box = page.locator('#viewport').bounding_box()
                assert abs(box['width'] / box['height'] - .8) < .001
                return (box['x'] + box['width'] / 2, box['y'] + box['height'] / 2)

        def pointer():
            assert servers['office'].poll() is None
            raw = subprocess.check_output(['xdotool', 'getmouselocation', '--shell'],
                                          env=displays['office'], timeout=5, text=True)
            return tuple(map(int, re.findall(r'^[XY]=(\d+)$', raw, re.MULTILINE)))

        def automatic():
            # Use a private PID namespace when running this optional case so
            # auto-single can discover only this JWM. Never call host systemd.
            fake = work / 'bin'
            fake.mkdir()
            ctl = fake / 'systemctl'
            ctl.write_text('#!/bin/sh\necho "$@" >> "$HOME/ctl"\n'
                           'if [ "$2" = enable ] && [ -f "$HOME/deny" ]; then exit 1; fi\n')
            ctl.chmod(0o700)
            session = displays['office'] | dict(PATH=str(fake) + ':' + env['PATH'],
                                               LIBGL_ALWAYS_SOFTWARE='1', JWM_COMPOSITOR_API='glx',
                                               DBUS_SESSION_BUS_ADDRESS='unix:path=' + str(work / 'absent'))
            ipc = work / 'jwm-ipc.sock'
            settings = remote / 'phone-access.json'
            unit = work / 'config/systemd/user/jwm-remote-phone.service'
            def cli(*args, ok=True):
                result = subprocess.run([binary, 'phone-access', *args], env=session,
                                        capture_output=True, timeout=8, text=True)
                assert (result.returncode == 0) == ok, result.stderr
                return result.stdout

            def xdo(*args):
                assert servers['office'].poll() is None
                return subprocess.run(['xdotool', *args], env=session, capture_output=True,
                                      timeout=5, text=True).stdout.strip()

            def strip():
                return xdo('search', '--onlyvisible', '--name', '^Automatic phone access$')

            assert 'off' in cli('status')
            cli('enable', 'office', ok=False)  # No WM or lock monitor yet.
            cli('enable', 'home', '--allow-input', ok=False)
            assert not settings.exists() and not unit.exists()
            subprocess.run([jwm, '--backend', 'x11rb', '--gen-config'], env=session,
                           check=True, capture_output=True, timeout=15)
            template = work / 'config/jwm/config_x11.toml'
            text = re.sub(r'^(show_bar|compositor) = .*$', r'\1 = false', template.read_text(), flags=re.M)
            template.write_text(text + '\n[desktop_shell]\nenabled = false\n')
            wm = spawn('wm', ['--backend', 'x11rb'], session, jwm)
            wait_for('private JWM', ipc.is_socket, wm)
            wait_for('WM identity', lambda: 'window id #' in subprocess.check_output(
                ['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'], env=session, text=True), wm)
            (work / 'deny').touch()
            cli('enable', 'office', ok=False)
            assert not settings.exists() and not unit.exists()
            assert '--user disable --now' in (work / 'ctl').read_text()
            (work / 'deny').unlink()

            listener = cleanup.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
            listener.bind(str(work / 'status'))
            listener.settimeout(8)
            service = session | dict(NOTIFY_SOCKET=str(work / 'status'))
            service.pop('DISPLAY')
            def start_worker():
                worker = spawn('background', ['phone-access', 'serve'], service)
                assert listener.recv(128) == b'STATUS=Waiting for unlocked JWM desktop'
                assert listener.recv(128) == b'STATUS=Connecting to relay'
                assert listener.recv(128) == b'STATUS=Waiting for phone'
                assert not strip()
                return worker

            # Confirm is cancel-by-default. Enable only after an explicit
            # choice, then close the Hub before starting the background job.
            picker = spawn('access-picker', ['pick'], session)
            def dialog(title):
                wait_for(title, lambda: xdo('search', '--onlyvisible', '--name', f'^{re.escape(title)}$'),
                         picker, wm)

            for confirm in [False, True]:
                dialog('Remote Control')
                xdo('key', 'ctrl+p')
                dialog('Phone connection')
                xdo('type', 'always allow office')
                xdo('key', 'Return')
                dialog('Phone permissions')
                xdo('key', 'Return')
                dialog('Always allow this phone?')
                assert not settings.exists()
                if confirm:
                    xdo('key', 'Tab')
                xdo('key', 'Return')
                if confirm:
                    dialog('Automatic phone access enabled')
                    xdo('key', 'Return')
            dialog('Remote Control')
            xdo('key', 'Escape')
            assert picker.wait(timeout=6) == 0
            assert not json.loads(settings.read_text())['control']
            assert settings.stat().st_mode & 0o777 == 0o600
            assert bookmark in cli('status')
            assert 'WantedBy=default.target' in unit.read_text()
            assert 'phone-access serve' in unit.read_text() and 'relay.key' not in unit.read_text()
            worker = start_worker()

            # One-time desktop handoff. No long-term key goes through the
            # clipboard and no phone session may observe the pending code.
            new_root = work / 'new-desktop'
            new_root.mkdir(mode=0o700)
            new_env = displays['home'] | dict(HOME=str(new_root), XDG_CONFIG_HOME=str(new_root / 'config'),
                                               XDG_RUNTIME_DIR=str(new_root), XDG_STATE_HOME=str(new_root / 'state'))

            def quick(name):
                proc = spawn(name, ['invite', name, '--quick', '--relay', endpoint], session)
                token = wait_for('private one-use code', lambda: re.search(
                    r'(?m)^jwmjoin1-[a-zA-Z0-9_-]+$', (work / name).read_text()), proc, worker)[0]
                return proc, token

            def reject(token):
                result = subprocess.run([binary, 'enroll'], env=new_env, input=token + '\n',
                                        capture_output=True, timeout=9, text=True)
                assert result.returncode != 0 and token not in result.stderr

            # Run the controller's actual invitation flow as well as the
            # receiving desktop's clipboard flow. Never print the code.
            picker = spawn('invite-picker', ['pick'], session)
            dialog('Remote Control')
            xdo('key', 'ctrl+d')
            dialog('Devices')
            xdo('type', 'quick invite')
            xdo('key', 'Return')
            dialog('New desktop ID · e.g. office-pc')
            xdo('type', 'temporary')
            xdo('key', 'Return')
            for title in ('Connection name on this computer', 'How to connect'):
                dialog(title)
                xdo('key', 'Return')
            dialog('Copy a single-use invitation?')
            xdo('key', 'Tab', 'Return')
            dialog('Invitation copied')
            def copied():
                result = subprocess.run(['xclip', '-selection', 'clipboard', '-o'], env=session,
                                        capture_output=True, timeout=3, text=True)
                if result.returncode == 0 and re.fullmatch('jwmjoin1-[a-zA-Z0-9_-]+', result.stdout):
                    return result.stdout
            clipboard_code = wait_for('clipboard invitation', copied, worker, picker)
            targets = subprocess.check_output(['xclip', '-selection', 'clipboard', '-o', '-target', 'TARGETS'],
                                              env=session, text=True, timeout=3).splitlines()
            assert 'x-kde-passwordManagerHint' in targets and 'SAVE_TARGETS' not in targets
            assert subprocess.check_output(['xclip', '-selection', 'clipboard', '-o',
                                            '-target', 'x-kde-passwordManagerHint'], env=session,
                                           text=True, timeout=3) == 'secret'
            assert clipboard_code not in (work / 'invite-picker').read_text() + (work / 'background').read_text()
            xdo('key', 'Escape')
            dialog('Remote Control')
            xdo('key', 'Escape')
            assert picker.wait(timeout=6) == 0
            reject(clipboard_code)
            cancelled, stale = quick('cancelled')
            stop(cancelled)
            reject(stale)
            sender, token = quick('joined')
            raw = base64.urlsafe_b64decode(token.split('-', 1)[1] + '===')
            assert key.read_bytes().strip() not in raw
            # A tampered public certificate must fail before claiming.
            changed = 'jwmjoin1-' + base64.urlsafe_b64encode(raw[:-1] + bytes([raw[-1] ^ 1])).decode().rstrip('=')
            reject(changed)
            assert sender.poll() is None
            clip = subprocess.Popen(['xclip', '-selection', 'clipboard', '-quiet', '-i'], env=new_env,
                                    stdin=subprocess.PIPE, stderr=subprocess.DEVNULL)
            cleanup.callback(stop, clip)
            clip.stdin.write(token.encode())
            clip.stdin.close()
            joining = spawn('join-picker', ['pick'], new_env)
            def new_window(title, *keys):
                wait_for(title, lambda: subprocess.run(['xdotool', 'search', '--onlyvisible', '--name',
                         '^' + re.escape(title) + '$'], env=new_env, capture_output=True).returncode == 0,
                         joining, worker)
                subprocess.run(['xdotool', 'key', *keys], env=new_env, check=True, timeout=4)
            for shortcut, title in [('ctrl+j', 'Set up a computer'), ('ctrl+d', 'Devices')]:
                new_window('Remote Control', shortcut)
                new_window(title, 'ctrl+v')
                new_window('Join from clipboard?', 'Return')  # Cancel must not consume the code
                assert sender.poll() is None and not (new_root / 'config/jwm/remote/desktop.key').exists()
            new_window('Remote Control', 'ctrl+v')
            new_window('Join from clipboard?', 'Tab', 'Return')
            new_window('Desktop joined', 'Return')
            new_window('Remote Control', 'Escape')
            assert joining.wait(timeout=6) == 0 and sender.wait(timeout=6) == 0
            joined = new_root / 'config/jwm/remote'
            assert (joined / 'relay.key').read_bytes() == key.read_bytes()
            assert (joined / 'desktop.key').read_bytes() == (remote / 'hosts/joined.key').read_bytes()
            assert not (new_root / 'config/systemd/user/jwm-remote-host.service').exists()
            reject(token)
            assert token not in (work / 'join-picker').read_text() + (work / 'background').read_text()
            print('Quick desktop Ctrl+V, pinned TLS, consent, cancellation and single use passed.')
            profile = phone('first')
            tab = profile.pages[0]
            def post_input(grant, action):
                return tab.evaluate("""async ([token, action]) => (await fetch('/input', {
                    method: 'POST', headers: {'Content-Type': 'application/json',
                        'Authorization': 'Bearer ' + token}, body: JSON.stringify(action)
                })).status""", [grant if isinstance(grant, str) else grant.value.json()['token'], action])

            def file_request(page, grant, action, expected):
                result = page.evaluate("""async ([token, action]) => {
                    const response = await fetch('/files', {
                        method: 'POST', headers: {'Content-Type': 'application/json',
                            'Authorization': 'Bearer ' + token}, body: JSON.stringify(action)
                    });
                    return [response.status, response.status === 200 ? await response.json() : null];
                }""", [grant.value.json()['token'], action])
                assert result[0] == expected, (action['op'], result[0], expected)
                return result[1]

            def query(name):
                with socket.socket(socket.AF_UNIX) as peer:
                    peer.settimeout(2)
                    peer.connect(str(ipc))
                    peer.sendall(json.dumps({'query': name}).encode() + b'\n')
                    return json.loads(peer.makefile('rb').readline())['data']

            def shortcut(action):
                with tab.expect_response('**/input') as sent:
                    tab.tap(f'#jwm-keys [data-action="{action}"]')
                assert sent.value.status == 204, (action, sent.value.status)

            def capturing():
                state = subprocess.check_output(['xprop', '-root', '_JWM_REMOTE_CAPTURE_OWNER'],
                                                env=session, text=True, timeout=4)
                return 'window id #' in state

            # Use the actual keys just handed off. An idle phone service
            # must leave the sole X11 capture slot to a native relay viewer.
            wait_for('no idle capture after invitation', lambda: not capturing(), worker)
            route = ['--relay', 'joined@' + endpoint, '--relay-key-file', key]
            native = spawn('native-host', ['host', '--once', '--capture-source', 'root',
                           '--key-file', joined / 'desktop.key', *route], session)
            wait_for('native host', lambda: 'registered at relay' in (work / 'native-host').read_text(),
                     native, worker)
            viewer = ['connect', '--view-only', '--jpeg', '--toggle', '--key-file', remote / 'hosts/joined.key',
                      *route]
            controller = spawn('native-viewer', viewer, displays['home'])
            wait_for('native relay viewer', lambda: 'connected; view-only' in (work / 'native-viewer').read_text(),
                     controller, native, worker)
            assert capturing()
            with tab.expect_response('**/pair') as busy:
                tab.goto(bookmark)
            assert busy.value.status == 409
            tab.wait_for_selector('#pair-error:text("正在共享屏幕")')
            assert tab.is_hidden('#remote') and not strip() and controller.poll() is None
            subprocess.run([binary, *viewer], env=displays['home'], timeout=8, check=True, capture_output=True)
            assert controller.wait(timeout=8) == 0 and native.wait(timeout=8) == 0
            wait_for('native capture closed', lambda: not capturing(), worker)
            with tab.expect_response('**/pair') as grant:
                tab.tap('#connect')
            connected(tab, 'office', 'view')
            assert capturing()
            assert tab.is_hidden('#jwm-toggle') and grant.value.json().get('jwm_shortcuts') is None
            assert grant.value.json().get('jwm_swipes') is None
            assert post_input(grant, dict(type='jwm', action='app_launcher')) == 403
            assert '自动连接' in tab.text_content('#device-hint')
            assert listener.recv(128) == b'STATUS=Phone connected'
            wait_for('visible stop button', strip, worker)
            tab.tap('#disconnect')
            assert listener.recv(128) == b'STATUS=Waiting for phone'
            wait_for('no window while idle', lambda: not strip(), worker)
            wait_for('phone capture closed', lambda: not capturing(), worker)
            print('Native relay viewer, busy response, phone handoff and idle capture release passed.')
            tab.tap('#connect')
            connected(tab, 'office', 'view')
            assert listener.recv(128) == b'STATUS=Phone connected'
            window = wait_for('visible stop button', strip, worker)
            xdo('mousemove', '--window', window, '316', '33', 'click', '1')
            assert worker.wait(timeout=6) == 0
            assert not settings.exists() and not unit.exists()
            tab.goto('about:blank')
            cli('enable', 'office', '--allow-input')
            worker = start_worker()
            with tab.expect_response('**/pair') as grant:
                tab.goto(bookmark)
            connected(tab, 'office', 'control')
            assert listener.recv(128) == b'STATUS=Phone connected'
            assert post_input(grant, dict(type='jwm', action='unknown')) == 422
            assert post_input(grant, dict(type='jwm', action='tag1', args=4)) == 400
            # A private Xvfb has no physical touchpad. The phone can still
            # use this WM's live bindings, including the configured distance.
            swipes = grant.value.json()['jwm_swipes']
            assert swipes['threshold'] == query('get_gesture')['swipe_threshold']
            assert all(set(item) == {'fingers', 'direction', 'action'} for item in swipes['bindings'])
            cdp = tab.context.new_cdp_session(tab)
            box = tab.locator('#picture').bounding_box()
            x, y = box['x'] + box['width'] / 2, box['y'] + box['height'] / 2
            for dx, action, desktop in [(90, 'next_tag', '1'), (-90, 'prev_tag', '0')]:
                for kind, delta in [('touchStart', 0), ('touchMove', dx)]:
                    cdp.send('Input.dispatchTouchEvent', dict(type=kind, touchPoints=[
                        dict(id=i, x=x + (i - 1) * 40 + delta, y=y) for i in range(3)]))
                tab.wait_for_selector('#swipe-preview')
                with tab.expect_response('**/input') as sent:
                    cdp.send('Input.dispatchTouchEvent', dict(type='touchEnd', touchPoints=[]))
                assert sent.value.status == 204
                assert sent.value.request.post_data_json == dict(type='jwm', action=action)
                wait_for('workspace swipe', lambda: xdo('get_desktop') == desktop, worker, wm)
            cdp.detach()
            xdo('keydown', 'Control_L')
            try:
                assert post_input(grant, dict(type='jwm', action='app_launcher')) == 422
                assert not query('get_system_ui')['active']
            finally:
                xdo('keyup', 'Control_L')
            tab.tap('#jwm-toggle')
            assert tab.locator('#jwm-groups button').count() == 5
            shortcut('app_launcher')
            wait_for('native launcher', lambda: query('get_system_ui')['kind'] == 'launcher', wm, worker)
            tab.tap('[data-key="Escape"]')
            wait_for('close launcher', lambda: not query('get_system_ui')['active'], wm, worker)
            tab.tap('#jwm-toggle')
            tab.get_by_role('button', name='工作区', exact=True).tap()
            for tag in [2, 1]:
                shortcut(f'tag{tag}')
                wait_for(f'workspace {tag}', lambda: xdo('get_desktop') == str(tag - 1), wm, worker)
            tab.get_by_role('button', name='布局', exact=True).tap()
            for layout in ['grid', 'monocle', 'float', 'scrolling', 'centered_master',
                           'three_col', 'bstack', 'tile']:
                shortcut(layout)
                current = query('get_layout')['layout']
                assert current == f'LayoutEnum("{layout.replace("_", "")}")', (layout, current)
            print('JWM launcher, Escape, workspaces, tiling and shortcut permissions passed.')
            # Existing sessions cannot see or operate a second browser's QR.
            original = grant.value.json()['browser_id']
            assert original in cli('browsers', 'office')
            assert original in tab.text_content('#device-hint')
            cli('add-browser', 'office')
            canceled = scan('office', worker, 'Add browser')
            tab.wait_for_selector('#recovery-message:text("添加浏览器")')
            assert post_input(grant, dict(type='key', key='Enter')) == 423
            xdo('key', 'Escape')
            wait_for('closed browser QR', lambda: not xdo('search', '--onlyvisible', '--name', '^Add browser$'),
                     wm, worker)
            connected(tab, 'office', 'control')
            another = phone('second')
            peer = another.pages[0]
            peer.goto(canceled)
            peer.wait_for_selector('#enroll-steps:text("Add browser")')
            assert peer.is_hidden('#remote')
            picker = spawn('add-picker', ['pick'], session)
            dialog('Remote Control')
            xdo('key', 'ctrl+p')
            dialog('Phone connection')
            xdo('type', 'add browser office')
            xdo('key', 'Return')
            dialog('Add a trusted browser?')
            xdo('key', 'Tab')
            xdo('key', 'Return')
            code = scan('office', worker, 'Add browser')
            assert not xdo('search', '--onlyvisible', '--name', '^Remote Control$')
            assert code not in (work / 'background').read_text() and code != canceled
            assert code.partition('#')[0] == bookmark and code != url
            with peer.expect_response('**/pair') as other_grant:
                peer.goto(code)
            connected(peer, 'office', 'control')
            connected(tab, 'office', 'control')
            dialog('Remote Control')
            xdo('key', 'Escape')
            assert picker.wait(timeout=6) == 0
            added = other_grant.value.json()['browser_id']
            retired = other_grant.value.json()['token']
            assert added != original and added in cli('browsers', 'office')
            # Two active streams must leave relay capacity for API requests.
            if tab.evaluate("""async () => typeof VideoDecoder !== 'undefined' &&
                (await VideoDecoder.isConfigSupported({ codec: 'avc1.42C02A' })).supported"""):
                tab.wait_for_selector('#video:visible')
                peer.wait_for_selector('#video:visible')
                assert tab.is_visible('#video')
            # Keep both profiles active. A fresh request from the overview
            # must not borrow the other browser's last high-detail JPEG.
            peer.tap('#zoom')
            resolution(peer, 2560, 1600)
            resolution(tab, 1280, 800)
            # The high-detail JPEG and the other phone's live stream share
            # one capture. A reader must not hide another user's pointer.
            def cursor_patch():
                return peer.evaluate("""() => {
                    const image = document.getElementById('screen');
                    if (!image.complete || image.naturalWidth !== 2560) return null;
                    const patch = document.createElement('canvas');
                    patch.width = patch.height = 64;
                    patch.getContext('2d').drawImage(image, 1504, 768, 64, 64, 0, 0, 64, 64);
                    return patch.toDataURL();
                }""")

            def exit_reading(page):
                if page.is_hidden('#focus-mode'):
                    page.touchscreen.tap(195, 410)
                page.tap('#focus-mode')
                page.wait_for_selector('#remote:not([data-reading]) #disconnect')

            assert post_input(grant, dict(type='move', x=.2, y=.5)) == 204
            peer.tap('#reading')
            peer.wait_for_selector('#remote[data-reading]')
            blank = wait_for('empty cursor region', cursor_patch, wm, worker)
            assert post_input(grant, dict(type='move', x=.6, y=.5)) == 204
            wait_for('pointer for second viewer', lambda: cursor_patch() not in (blank, None), wm, worker)
            stationary = pointer()
            streaming = tab.is_visible('#video')
            tab.tap('#reading')
            wait_for('both phones reading', lambda: cursor_patch() == blank, wm, worker)
            if streaming:
                tab.wait_for_selector('#video:visible')
            exit_reading(tab)
            wait_for('pointer restored on exit', lambda: cursor_patch() not in (blank, None), wm, worker)
            exit_reading(peer)
            assert pointer() == stationary
            print('Reading shared by two phones hides and restores only the captured cursor.')
            assert post_input(grant, dict(type='down', x=.2, y=.5)) == 204
            assert post_input(other_grant, dict(type='release')) == 429
            assert post_input(grant, dict(type='up', x=.2, y=.5)) == 204
            assert post_input(other_grant, dict(type='move', x=.8, y=.5)) == 204
            resolution(tab, 1280, 800)
            resolution(peer, 2560, 1600)
            peer.tap('#disconnect')
            assert post_input(grant, dict(type='move', x=.2, y=.5)) == 204
            peer.goto(bookmark)
            connected(peer, 'office', 'control')
            assert post_input(grant, dict(type='move', x=.2, y=.5)) == 204
            assert post_input(retired, dict(type='move', x=.8, y=.5)) == 401
            stranger_profile = phone('untrusted')
            stranger = stranger_profile.pages[0]
            stranger.goto(code)
            stranger.wait_for_selector('#pair-form[data-enroll] #pin:enabled')
            assert stranger.is_hidden('#remote')
            stranger_profile.close()
            another.close()
            stop(wm)
            assert worker.wait(timeout=7) != 0  # systemd retries on lost lock monitoring
            assert settings.exists()
            cli('set-permissions', 'office', added, '--allow-clipboard', '--allow-files')
            assert 'Text' in cli('browsers', 'office')
            tab.goto('about:blank')
            ipc.unlink(missing_ok=True)
            # Simulate the login manager starting the helper before unlock.
            # There must be no relay registration until a live WM confirms it.
            with socket.socket(socket.AF_UNIX) as locked:
                locked.bind(str(ipc))
                locked.listen()
                locked.settimeout(8)
                worker = spawn('background', ['phone-access', 'serve'], service)
                assert listener.recv(128) == b'STATUS=Waiting for unlocked JWM desktop'
                with locked.accept()[0] as peer:
                    assert b'get_system_ui' in peer.recv(512)
                    peer.sendall(b'{"success":true,"data":{"active":true,"kind":"lock_screen"}}\n')
                assert not strip()
                assert worker.poll() is None
            ipc.unlink()
            wm = spawn('wm', ['--backend', 'x11rb'], session, jwm)
            wait_for('private JWM restart', ipc.is_socket, wm)
            assert listener.recv(128) == b'STATUS=Connecting to relay'
            assert listener.recv(128) == b'STATUS=Waiting for phone'
            with tab.expect_response('**/pair') as first_grant:
                tab.goto(bookmark)
            connected(tab, 'office', 'control')
            assert not any(first_grant.value.json()['services'].values())
            assert listener.recv(128) == b'STATUS=Phone connected'
            another = phone('second')
            peer = another.pages[0]
            with peer.expect_response('**/pair') as other_grant:
                peer.goto(bookmark)
            connected(peer, 'office', 'control')
            assert added in peer.text_content('#device-hint')
            services = other_grant.value.json()['services']
            assert services['clipboard'] and services['files'] and sum(services.values()) == 2
            file_request(tab, first_grant, dict(op='list'), 403)
            # Leave a complete but unpublished upload pending until local
            # revocation. Neither a rename nor another phone can publish it.
            pending = file_request(peer, other_grant, dict(op='begin', name='pending.txt', size=2), 200)
            file_request(peer, other_grant, dict(op='append', id=pending['id'], offset=0, data='b2s='), 204)
            inbox = work / 'Downloads/JWM Remote/Inbox'
            assert len(list(inbox.iterdir())) == 1 and not (inbox / 'pending.txt').exists()
            finish = dict(op='finish', id=pending['id'])
            file_request(tab, first_grant, finish, 403)
            picker = spawn('revoke-picker', ['pick'], session)
            dialog('Remote Control')
            xdo('key', 'ctrl+d')
            dialog('Devices')
            xdo('type', added)
            xdo('key', 'Return')
            dialog('Manage browser')
            xdo('type', 'rename')
            xdo('key', 'Return')
            dialog('Rename browser')
            xdo('type', 'work-mobile')
            xdo('key', 'Return')
            dialog('Remote Control')
            assert 'work-mobile' in cli('browsers', 'office')
            assert post_input(other_grant, dict(type='move', x=.2, y=.5)) == 204
            xdo('key', 'ctrl+p')
            dialog('Phone connection')
            xdo('type', 'manage browsers office')
            xdo('key', 'Return')
            dialog('Paired browsers')
            xdo('type', 'work-mobile')
            xdo('key', 'Return')
            dialog('Manage browser')
            xdo('type', 'revoke')
            xdo('key', 'Return')
            dialog('Revoke browser?')
            xdo('key', 'Tab')
            xdo('key', 'Return')
            dialog('Remote Control')
            xdo('key', 'Escape')
            assert picker.wait(timeout=6) == 0
            peer.wait_for_selector('body[data-state="ended"] #connect:enabled')
            assert peer.is_hidden('#remote') and original in cli('browsers', 'office')
            assert added not in cli('browsers', 'office')
            cli('revoke-browser', 'office', original, ok=False)  # last needs route-wide consent
            assert post_input(other_grant, dict(type='move', x=.8, y=.5)) == 401
            file_request(peer, other_grant, finish, 401)
            wait_for('pending upload cleanup', lambda: not list(inbox.iterdir()), wm, worker)
            assert post_input(first_grant, dict(type='move', x=.3, y=.5)) == 204
            peer.goto(bookmark)
            peer.wait_for_selector('#pair-error:text("未获授权")')
            another.close()
            picker = spawn('grant-picker', ['pick'], session)
            dialog('Remote Control')
            xdo('key', 'ctrl+d')
            dialog('Devices')
            xdo('type', original)
            xdo('key', 'Return')
            dialog('Manage browser')
            xdo('key', 'Return')
            dialog('Browser permissions')
            xdo('key', 'Return')  # Clipboard
            for confirm in (False, True):
                dialog('Browser permissions')
                xdo('key', 'End', 'Up', 'Return')
                dialog('Change browser permissions?')
                if confirm:
                    xdo('key', 'Tab')
                xdo('key', 'Return')
                if not confirm:
                    assert 'Text' not in cli('browsers', 'office')
                    assert post_input(first_grant, dict(type='move', x=.4, y=.5)) == 204
            dialog('Remote Control')
            xdo('key', 'Escape')
            assert picker.wait(timeout=6) == 0
            assert 'Text' in cli('browsers', 'office')
            tab.wait_for_selector('body[data-state="ended"] #connect:enabled')
            assert post_input(first_grant, dict(type='move', x=.4, y=.5)) == 401
            with tab.expect_response('**/pair') as changed:
                tab.tap('#connect')
            connected(tab, 'office', 'control')
            services = changed.value.json()['services']
            assert services['clipboard'] and sum(services.values()) == 1
            print('Device manager permission confirmation, invalidation and reauthorization passed.')
            print('Multi-browser QR, privacy pause, parallel control, restart and individual revocation passed.')
            cli('disable')
            assert worker.wait(timeout=6) == 0
            stop(wm)
            assert not unit.exists() and not settings.exists()
            profile.close()
            ipc.unlink(missing_ok=True)
            print('Automatic access, login discovery, control ceiling, background reconnect, local stop and WM loss passed.')

        first = phone('first')
        assert home.poll() is None, (work / 'home').read_text()
        assert office.poll() is None, (work / 'office').read_text()
        page = first.pages[0]
        # A dropped first challenge must not lose the secret before it can
        # be used. The visible address and the browser's storage stay clean.
        page.route('**/challenge', lambda route: route.abort('connectionreset'), times=2)
        page.goto(url)
        page.wait_for_selector('#connect:enabled:text("重试配对")')
        assert page.url == bookmark and page.is_hidden('#pin')
        assert page.evaluate('localStorage.length + sessionStorage.length') == 0
        page.tap('#connect')
        connected(page, 'office', 'control')
        # A home shortcut may launch only the clean bookmark. No invitation
        # or cached desktop data belongs in the manifest or service worker.
        assert page.get_attribute('link[rel=manifest]', 'href') == '/app.webmanifest'
        manifest = page.evaluate('fetch("/app.webmanifest").then(r => r.json())')
        assert manifest['id'] == manifest['start_url'] == '/connect'
        assert manifest['display'] == 'standalone'
        for icon in manifest['icons']:
            asset = page.evaluate("""async src => {
                const r = await fetch(src);
                const bitmap = await createImageBitmap(await r.blob());
                return [r.headers.get('Cache-Control'), bitmap.width, bitmap.height];
            }""", icon['src'])
            assert asset[0] == 'no-store'
            dimensions = asset[1:]
            assert icon['sizes'] == f'{dimensions[0]}x{dimensions[1]}'
        scope = page.evaluate("""Promise.race([
            navigator.serviceWorker.ready.then(worker => worker.scope),
            new Promise(resolve => setTimeout(() => resolve('unavailable'), 5000))])""")
        if scope != bookmark:
            raise AssertionError(page.evaluate('navigator.serviceWorker.register("/offline.js", {scope: "/connect"}).catch(e => e.message)'))
        assert page.evaluate('caches.keys()') == []
        page.tap('#focus-mode')
        page.wait_for_selector('#remote[data-focus]')
        wait_for('immersive mode', lambda: page.evaluate(
            '!document.fullscreenEnabled || document.fullscreenElement?.id === "remote"'), office)
        page.tap('#focus-mode')
        page.wait_for_selector('#remote:not([data-focus])')
        page.tap('#details')
        page.tap('[aria-controls="devices-panel"]')
        assert page.is_visible('#home-install summary')
        page.tap('#add-device summary')
        page.fill('#device-name', 'Home')
        home_bookmark = other.partition('#')[0]
        for bad in (home_bookmark + '#pair=not-a-secret', home_bookmark + '?pin=123', bookmark):
            page.fill('#device-url', bad)
            page.tap('#save-device')
            assert page.evaluate('localStorage.length') == 0
        page.fill('#device-url', home_bookmark)
        page.tap('#save-device')
        assert page.get_attribute('#device-list a', 'href') == home_bookmark
        assert page.evaluate('localStorage.length') == 1
        page.tap('#device-list button')
        assert page.evaluate('localStorage.length') == 0
        page.tap('#close-info')
        # Send a real IME commit through the remembered relay. Exercise
        # the full character limit across multiple X11 mapping batches.
        page.tap('#keyboard')
        ime = first.new_cdp_session(page)
        ime.send('Input.imeSetComposition', dict(text='nihao', selectionStart=5, selectionEnd=5))
        assert page.inner_text('#preedit') == 'nihao'
        line = '你好！' + ''.join(chr(0x4e00 + i) for i in range(125))
        with page.expect_response('**/input') as reply:
            ime.send('Input.insertText', dict(text=line))
        assert reply.value.status == 204
        assert reply.value.request.post_data_json == dict(type='text', text=line)
        assert page.is_hidden('#preedit')
        ime.detach()
        page.tap('#keyboard')
        resolution(page, 1280, 800)
        page.tap('#zoom')
        resolution(page, 2560, 1600)
        page.tap('#details')
        assert page.is_visible('#detail-quality')
        page.tap('#save-data')
        resolution(page, 1280, 800)
        assert page.inner_text('#magnification') == '250%'
        page.tap('#save-data')
        resolution(page, 2560, 1600)
        page.tap('#close-info')
        page.tap('#zoom')
        resolution(page, 1280, 800)
        for index, expected in [('0', 640), ('1', 1920)]:
            x, y = display(page, index)
            resolution(page, 2560, 1600)
            with page.expect_response('**/input') as reply:
                page.touchscreen.tap(x, y)
            assert reply.value.status == 204
            actual_x, actual_y = pointer()
            assert abs(actual_x - expected) <= 2 and abs(actual_y - 800) <= 3
        display(page, 'all')
        resolution(page, 1280, 800)
        page.reload()
        connected(page, 'office', 'control')
        assert page.is_hidden('#bookmark-hint')
        page.tap('#disconnect')
        first.set_offline(True)
        page.goto(bookmark)
        page.get_by_text('电脑暂时离线', exact=True).wait_for()
        assert page.locator('#screen').count() == 0
        first.set_offline(False)
        page.tap('a[href="/connect"]')
        connected(page, 'office', 'control')
        assert page.evaluate('caches.keys()') == []
        print('PWA start URL, icons, fullscreen, offline retry, saved links and data isolation passed.')
        page.tap('#disconnect')
        page.tap('#connect')
        connected(page, 'office', 'control')
        guest = phone('guest')
        stranger = guest.pages[0]
        stranger.goto(url)
        stranger.wait_for_selector('#pair-form[data-enroll] #pin:enabled')
        assert stranger.is_hidden('#remote')
        guest.close()
        assert home.poll() is None, (work / 'home').read_text()
        with page.expect_response('**/pair') as result:
            page.goto(other)
        # A scoped share must not reveal other monitor names or geometry,
        # even to the authenticated browser.
        assert result.value.json().get('layout') is None
        connected(page, 'home', 'view')
        first.close()
        stop(office)
        stop(home)
        assert len(list((remote / 'phones').glob('*/route.json'))) == 2
        if jwm:
            automatic()
        home, office = reopen('home', True), reopen('office', False)
        resumed = phone('first')
        page = resumed.pages[0]
        page.goto(other.partition('#')[0])
        connected(page, 'home', 'view')
        page.goto(bookmark)
        connected(page, 'office', 'view')
        before = pointer()
        page.touchscreen.tap(*display(page, '1'))
        display(page, 'all')
        assert pointer() == before
        resumed.close()
        stop(office)
        office = share('office', True)
        wait_for('restarted host', lambda: subprocess.run(
            ['xdotool', 'search', '--onlyvisible', '--name', '^Share with phone$'],
            env=displays['office'], capture_output=True).returncode == 0, office)
        second = phone('first')
        page = second.pages[0]
        # A link in another site sends cross-site navigation headers. A bad
        # link must explain the failure even without loading phone.js.
        bad = page.goto(bookmark + '?from=chat')
        assert bad.status == 404 and '无法打开手机遥控' in page.inner_text('body')
        assert 'from=chat' not in page.content()
        landing = 'https://links.invalid/'
        page.route(landing, lambda route: route.fulfill(
            content_type='text/html', body=f'<a href="{bookmark}/">Open JWM</a>'), times=1)
        page.goto(landing)
        with page.expect_response(bookmark + '/') as navigation:
            page.tap('a')
        site = navigation.value.request.header_value('sec-fetch-site')
        assert site == 'cross-site', site
        assert navigation.value.status == 200
        connected(page, 'office', 'control')
        assert page.url == bookmark
        assert page.is_hidden('#bookmark-hint')
        display(page, '1')
        assert servers['office'].poll() is None
        subprocess.run(['xrandr', '--delmonitor', 'RIGHT'], env=displays['office'],
                       timeout=5, check=True, capture_output=True)
        page.wait_for_selector('body[data-state="connected"] #display-picker[hidden]', state='attached')
        assert not page.locator('#viewport[data-crop]').count()
        assert '布局已变' in page.inner_text('#notice')
        subprocess.run([binary, 'phone', '--relay', 'office@' + endpoint, '--forget'],
                       check=True, timeout=5, env=env)
        assert office.wait(timeout=6) == 0
        assert len(list((remote / 'phones').glob('*/route.json'))) == 1
        office = share('office', True)
        fresh = scan('office', office)
        assert fresh != url and fresh.partition('#')[0] == bookmark
        # A fresh host rejects the previous page's token. It must not be
        # silently paired again or display the last frame in the background.
        page.wait_for_selector('body[data-state="ended"] #connect:enabled')
        assert page.is_hidden('#remote') and page.get_attribute('#screen', 'src') is None
        page.goto('about:blank')
        page.goto(url)
        page.wait_for_selector('#pair-error:text("已失效")')
        assert page.is_hidden('#remote')
        page.goto(other.partition('#')[0])
        connected(page, 'home', 'view')
        print('Two QR routes, retry, Hub reopen, multi-display XTEST, hotplug, restart, isolation and revocation passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--jwm', type=Path, help='Also test automatic access in a private PID namespace')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-phone-pair-') as name:
        run(args.binary.resolve(), Path(name), (args.relay_binary or args.binary).resolve(),
            args.jwm.resolve() if args.jwm else None)
