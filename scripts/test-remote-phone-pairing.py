#!/usr/bin/env python3
"""Real QR, relay and persistent browser test on two private Xvfb desktops.

Requires ImageMagick, xdotool, Python playwright, pillow and zxing-cpp.
Use playwright install chromium or set CHROMIUM_PATH. No real profile is used.
"""
import argparse
from contextlib import ExitStack
from io import BytesIO
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile

from PIL import Image
from playwright.sync_api import sync_playwright
import zxingcpp

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-phone.py')))
launch, stop, wait_for = (helpers[k] for k in ('launch', 'stop', 'wait_for'))


def run(binary, work, relay_binary):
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

        key = work / 'relay.key'
        subprocess.run([binary, 'keygen', '--output', key], check=True, env=env, capture_output=True)
        args = ['relay', '--listen', '127.0.0.1:0', '--relay-key-file', key]
        for name in ('office', 'home'):
            args.extend(['--phone-id', name, '--phone-listen', '127.0.0.1:0'])
        relay = spawn('relay', args, executable=relay_binary)
        endpoint = wait_for('private relay', lambda: re.search(
            r'relay listening on (127\.0\.0\.1:\d+)', (work / 'relay').read_text()), relay)[1]
        displays = {}
        for name in ('office', 'home'):
            server, display = launch()
            cleanup.callback(stop, server)
            displays[name] = env | {'DISPLAY': display}

        def share(name, control=False):
            args = ['phone', '--remember', '--gui', '--relay', name + '@' + endpoint,
                    '--relay-key-file', key]
            if control:
                args.append('--allow-input')
            return spawn(name, args, displays[name])

        def scan(name, process):
            def decode():
                display = displays[name]
                window = subprocess.run(['xdotool', 'search', '--onlyvisible', '--name',
                                         '^Share with phone$'], env=display, capture_output=True)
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

        def phone(profile):
            # Self-signed certificates on private loopback endpoints only.
            context = browser.launch_persistent_context(
                work / profile, executable_path=os.getenv('CHROMIUM_PATH'), ignore_https_errors=True,
                is_mobile=True, has_touch=True, viewport={'width': 390, 'height': 820})
            cleanup.callback(context.close)
            context.set_default_timeout(10000)
            return context

        def connected(page, name, mode):
            page.wait_for_selector(f'body[data-state="connected"][data-mode="{mode}"]')
            assert page.title().startswith(name + ' ·')
            assert '#' not in page.url and '?' not in page.url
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

        first = phone('first')
        assert home.poll() is None, (work / 'home').read_text()
        assert office.poll() is None, (work / 'office').read_text()
        page = first.pages[0]
        page.goto(url)
        connected(page, 'office', 'control')
        page.reload()
        connected(page, 'office', 'control')
        page.tap('#disconnect')
        page.tap('#connect')
        connected(page, 'office', 'control')
        guest = phone('guest')
        stranger = guest.pages[0]
        stranger.goto(url)
        stranger.wait_for_selector('#pair-error:text("其他浏览器")')
        assert stranger.is_hidden('#remote')
        guest.close()
        assert home.poll() is None, (work / 'home').read_text()
        page.goto(other)
        connected(page, 'home', 'view')
        first.close()
        stop(office)
        office = share('office', True)
        wait_for('restarted host', lambda: subprocess.run(
            ['xdotool', 'search', '--onlyvisible', '--name', '^Share with phone$'],
            env=displays['office'], capture_output=True).returncode == 0, office)
        second = phone('first')
        page = second.pages[0]
        page.goto(bookmark)
        connected(page, 'office', 'control')
        subprocess.run([binary, 'phone', '--relay', 'office@' + endpoint, '--forget'],
                       check=True, timeout=5, env=env)
        assert office.wait(timeout=6) == 0
        office = share('office', True)
        fresh = scan('office', office)
        assert fresh != url and fresh.partition('#')[0] == bookmark
        page.goto('about:blank')
        page.goto(url)
        page.wait_for_selector('#pair-error:text("已失效")')
        assert page.is_hidden('#remote')
        page.goto(other.partition('#')[0])
        connected(page, 'home', 'view')
        print('Two QR routes, refresh, disconnect, browser and host restart, isolation and revocation passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay-binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-phone-pair-') as name:
        run(args.binary.resolve(), Path(name), (args.relay_binary or args.binary).resolve())
