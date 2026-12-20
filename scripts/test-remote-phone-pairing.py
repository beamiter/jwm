#!/usr/bin/env python3
"""Real QR, relay and persistent browser test on two private Xvfb desktops.

Requires ImageMagick, xdotool, xrandr, Python playwright, pillow and zxing-cpp.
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
            server, display = launch()
            cleanup.callback(stop, server)
            servers[name] = server
            displays[name] = env | {'DISPLAY': display}
            for label, x, output in [('LEFT', 0, 'screen'), ('RIGHT', 640, 'none')]:
                assert server.poll() is None
                subprocess.run(['xrandr', '--setmonitor', label, f'640/170x800/210+{x}+0', output],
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
        for index, expected in [('0', 320), ('1', 960)]:
            x, y = display(page, index)
            with page.expect_response('**/input') as reply:
                page.touchscreen.tap(x, y)
            assert reply.value.status == 204
            actual_x, actual_y = pointer()
            assert abs(actual_x - expected) <= 2 and abs(actual_y - 400) <= 2
        display(page, 'all')
        page.reload()
        connected(page, 'office', 'control')
        assert page.is_hidden('#bookmark-hint')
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
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-phone-pair-') as name:
        run(args.binary.resolve(), Path(name), (args.relay_binary or args.binary).resolve())
