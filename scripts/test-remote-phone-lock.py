#!/usr/bin/env python3
"""Loopback relay, Chromium and private Xvfb. A test WM checks keyboard delivery,
never contacts PAM and never uses the caller's desktop or systemd.
Requires the phone pairing test dependencies plus python-xlib.
"""
import argparse
from contextlib import ExitStack
from io import BytesIO
import json
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
helpers = runpy.run_path(str(HERE / 'test-remote-phone.py'))
launch, stop, wait_for = (helpers[k] for k in ('launch', 'stop', 'wait_for'))
SAMPLE = 'Test keys !!23-+ "Q"'


def fixture(server_pid):
    # Only serve the private Xvfb created by the parent of this test.
    server = Path(f'/proc/{server_pid}')
    assert str(os.getppid()) == (server / 'stat').read_text().split()[3]
    assert (server / 'comm').read_text().strip() == 'Xvfb'
    assert Path(os.environ['XDG_RUNTIME_DIR']) == Path.cwd()
    from Xlib import X, Xatom, XK, display
    d = display.Display()
    root = d.screen().root
    target = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent, X.InputOutput,
                                X.CopyFromParent, override_redirect=True, event_mask=X.KeyPressMask)
    for w in (target, root):
        w.change_property(d.intern_atom('_NET_SUPPORTING_WM_CHECK'), Xatom.WINDOW, 32, [target.id])
    target.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, b'jwm')
    d.sync()
    state = Path('locked')

    def keyboard():
        line = None
        while True:
            event = d.next_event()
            if event.type != X.KeyPress:
                continue
            assert event.window.id == target.id and event.send_event
            sym = d.keycode_to_keysym(event.detail, int(bool(event.state & X.ShiftMask)))
            if sym == XK.XK_Escape:
                line = ''
            elif sym == XK.XK_Return:
                if line == SAMPLE:
                    state.unlink()
                else:
                    Path('rejected').touch()
                line = None
            elif line is not None:
                line += chr(sym)

    threading.Thread(target=keyboard, daemon=True).start()
    with socket.socket(socket.AF_UNIX) as server:
        server.bind('jwm-ipc.sock')
        server.listen()
        while True:
            peer, _ = server.accept()
            with peer, peer.makefile('rb') as reader:
                for line in reader:
                    assert json.loads(line) == {'query': 'get_system_ui'}
                    active = state.exists()
                    data = dict(active=active, kind='lock_screen' if active else None)
                    peer.sendall(json.dumps(dict(success=True, data=data)).encode() + b'\n')


def run(binary, work, native):
    from PIL import Image
    from playwright.sync_api import sync_playwright
    import zxingcpp
    env = {k: v for k, v in os.environ.items() if k not in
           ('DISPLAY', 'XAUTHORITY', 'WAYLAND_DISPLAY', 'DBUS_SESSION_BUS_ADDRESS', 'SESSION_MANAGER')
           and not k.startswith('JWM_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_SESSION_TYPE='x11',
               XDG_CONFIG_HOME=str(work / 'config'), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'), PATH=str(work) + ':' + env['PATH'])
    with ExitStack() as cleanup:
        server, env['DISPLAY'] = launch()
        cleanup.callback(stop, server)
        def spawn(*args):
            proc = subprocess.Popen(args, env=env, cwd=work, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.DEVNULL)
            cleanup.callback(stop, proc)
            return proc

        def cli(*args, ok=True):
            p = subprocess.run([binary, 'phone-access', *args], env=env, capture_output=True,
                               timeout=10, text=True)
            assert (p.returncode == 0) == ok, p.stderr
            return p.stdout

        ctl = work / 'systemctl'
        ctl.write_text('#!/bin/sh\nexit 0\n')
        ctl.chmod(0o700)
        remote = work / 'config/jwm/remote'
        remote.mkdir(mode=0o700, parents=True)
        key = remote / 'relay.key'
        subprocess.run([binary, 'keygen', '--output', key], env=env, check=True, capture_output=True)
        log = work / 'relay.log'
        relay = subprocess.Popen([binary, 'relay', '--listen', '127.0.0.1:0', '--relay-key-file', key,
                                  '--phone-id', 'office', '--phone-listen', '127.0.0.1:0'],
                                 env=env, stdout=cleanup.enter_context(log.open('wb')), stderr=subprocess.STDOUT)
        cleanup.callback(stop, relay)
        addr = wait_for('private relay', lambda: re.search(
            r'relay listening on (127\.0\.0\.1:\d+)', log.read_text()), relay)[1]
        share = spawn(binary, 'phone', '--allow-input', '--remember', '--gui', '--relay', 'office@' + addr,
                      '--relay-key-file', key)

        def scan():
            window = subprocess.run(['xdotool', 'search', '--onlyvisible', '--name', '^Share with phone$'],
                                    env=env, capture_output=True)
            if window.returncode:
                return None
            raw = subprocess.check_output(['import', '-window', window.stdout.strip(), 'png:-'], env=env, timeout=5)
            code = zxingcpp.read_barcode(Image.open(BytesIO(raw)).convert('RGB'))
            return code.text if code else None

        url = wait_for('test QR', scan, share, relay)
        bookmark = url.partition('#')[0]
        assert re.fullmatch(r'https://127\.0\.0\.1:\d+/connect', bookmark)
        pw = cleanup.enter_context(sync_playwright())
        browser = pw.chromium.launch(executable_path=os.getenv('CHROMIUM_PATH'), args=['--disable-gpu'])
        cleanup.callback(browser.close)
        def phone():
            context = browser.new_context(ignore_https_errors=True, is_mobile=True, has_touch=True,
                                          viewport={'width': 390, 'height': 820})
            page = context.new_page()
            page.set_default_timeout(16000)
            return page

        page = phone()
        page.on('pageerror', lambda e: print('Page error:', e.name, flush=True))
        page.goto(url)
        connected = 'body[data-state="connected"][data-mode="control"]'
        page.wait_for_selector(connected)
        page.click('#disconnect')
        page.goto('about:blank')
        stop(share)
        print('Temporary browser paired on private relay', flush=True)

        # A separate interpreter owns both the test IPC socket and the X11 WM window.
        wm_path = work / 'jwm'
        wm_path.symlink_to(sys.executable)
        wm = spawn(wm_path, str(Path(__file__).resolve()), '--fixture', str(server.pid))
        wait_for('test WM', (work / 'jwm-ipc.sock').is_socket, wm)
        identity = cli('browsers', 'office').split()[0]
        cli('enable', 'office', '--lock-keyboard', identity, ok=False)
        cli('enable', 'office', '--allow-input', '--lock-keyboard', 'unknown', ok=False)
        cli('enable', 'office', '--allow-input', '--lock-keyboard', identity)
        assert 'Lock keyboard enabled' in cli('status')
        listener = cleanup.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
        env['NOTIFY_SOCKET'] = str(work / 'notify')
        listener.bind(env['NOTIFY_SOCKET'])
        listener.settimeout(12)

        def start(needle):
            worker = spawn(binary, 'phone-access', 'serve')
            for _ in range(8):
                if needle in listener.recv(160):
                    return worker
            raise AssertionError('unexpected service state')

        worker = start(b'Waiting for phone')
        (work / 'locked').touch()
        assert worker.wait(timeout=10) != 0
        locked = start(b'Locked')
        visitor = phone()
        visitor.goto(bookmark)
        visitor.wait_for_selector('#connect:enabled')
        assert not visitor.is_visible('#lock-input')
        with page.expect_response('**/pair') as proof:
            page.goto(bookmark)
        page.wait_for_selector('#lock-input:visible')
        result = proof.value.json()
        assert 'token' not in result
        token = result['lock_keyboard']
        def post(path, data=None, ticket=token):
            return page.request.post(bookmark.removesuffix('/connect') + path,
                headers={'Origin': bookmark.removesuffix('/connect'), 'Content-Type': 'application/json',
                         'Authorization': 'Bearer ' + ticket}, data=data).status
        for path, data in [('/frame', None), ('/input', {}), ('/clipboard', {}),
                           ('/files', {}), ('/stream', None), ('/audio', None), ('/join', None)]:
            assert post(path, data) == 403, path
        assert post('/lock-keys', [65], 'not-a-ticket') == 401
        assert page.is_hidden('#remote')
        page.fill('#lock-input', 'wrong fixture text')
        page.click('#connect')
        page.wait_for_selector('#lock-input:visible')
        assert (work / 'rejected').exists() and (work / 'locked').exists()
        assert page.input_value('#lock-input') == ''
        assert post('/lock-keys', [65]) == 401
        print('Locked mode rejected unrelated requests and cleared failed input', flush=True)
        page.fill('#lock-input', SAMPLE)
        page.click('#connect')
        assert locked.wait(timeout=10) != 0 and not (work / 'locked').exists()
        time.sleep(5)
        worker = start(b'Waiting for phone')
        page.wait_for_selector(connected)
        assert post('/lock-keys', [65]) == 403
        assert page.is_hidden('#lock-input')
        assert page.evaluate('localStorage.length + sessionStorage.length') == 0
        print('Verified X11 key delivery, fresh browser proof and resumed desktop control', flush=True)
        if native:
            page.goto('about:blank')
            stop(worker)
            stop(wm)
            (work / 'jwm-ipc.sock').unlink()
            env.update(LIBGL_ALWAYS_SOFTWARE='1', JWM_COMPOSITOR_API='glx',
                       DBUS_SESSION_BUS_ADDRESS='unix:path=' + str(work / 'absent'))
            subprocess.run([native, '--backend', 'xcb', '--gen-config'], env=env,
                           check=True, capture_output=True, timeout=15)
            template = work / 'config/jwm/config_x11.toml'
            text = re.sub(r'^show_bar = .*$', 'show_bar = false', template.read_text(), flags=re.M)
            template.write_text(text + '\n[desktop_shell]\nenabled = false\n')
            wm = spawn(native, '--backend', 'xcb')
            ipc = work / 'jwm-ipc.sock'
            wait_for('private JWM', ipc.is_socket, wm)
            with socket.socket(socket.AF_UNIX) as client:
                client.settimeout(10)
                client.connect(str(ipc))
                # The child JWM on the owned Xvfb must own the private socket.
                import struct
                assert struct.unpack('3i', client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0] == wm.pid
                client.sendall(b'{"command":"lock_screen"}\n')
                reply = json.loads(client.makefile('rb').readline())
                assert reply['success'], reply.get('error')
            worker = start(b'Locked')
            page.goto(bookmark)
            page.wait_for_selector('#lock-input:visible')
            assert page.is_hidden('#remote')
            page.click('#cancel-lock')
            print('Native JWM XCB lock recognized by the paired browser. No PAM submission.', flush=True)
            stop(worker)
        cli('disable')
        worker.wait(timeout=10)


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--fixture':
        fixture(int(sys.argv[2]))
    else:
        parser = argparse.ArgumentParser()
        parser.add_argument('binary', type=Path)
        parser.add_argument('--jwm', type=Path, help='Also verify a real XCB lock on the private Xvfb')
        args = parser.parse_args()
        with tempfile.TemporaryDirectory() as temp:
            run(args.binary.resolve(), Path(temp), args.jwm.resolve() if args.jwm else None)
