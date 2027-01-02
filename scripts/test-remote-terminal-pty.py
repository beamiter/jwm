#!/usr/bin/env python3
"""Exercise a paired mobile browser with all five real applications and PTYs.

Run with a flat --bin-dir as for native-terminal-remote-smoke.py and the
dependencies of test-remote-phone-lock.py. All applications run on private
Xvfb with temporary homes. A test manager starts the real terminal worker.
Only a private loopback relay is used. No user desktop or login settings change.
Optionally --jwm PATH tests the native XCB lock on the private Xvfb. The
test never unlocks the screen or contacts PAM.
Use --stream 500 --hold 2 to send text and interrupt each PTY while
500 numbered lines per second arrive. No command is run by the test PTY.
Use --fresh-login --jwm PATH to repeat a full private desktop login.
Use --pause-resume to suspend sharing while typing and while reading history.
Use --check-counts to verify the relay check while closing test tabs.
Use --chords to verify custom combinations through the managed /terminal route.
Use --codex PATH --jwm PATH to tap through an offline Codex reply. Choose
--codex-view inline for touch history, or legacy-frost for a pre-upgrade
Frost in the test bin directory. The default tests full-screen pagination.
Add --codex-hold to hold down the pinned page keys on the touch screen.
Use --codex-swipe for raw touch scrolling, or --codex-swipe wrap to
exercise automatic reflow with alternating short and long output.
Use --rounds 2 --browser-away 100 to close and reopen a fresh Chromium
profile after real idle time. Only the loopback test certificate is pinned.
"""
import argparse
from functools import partial
import json
import os
from pathlib import Path
import re
import runpy
import select
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import tty
from types import SimpleNamespace
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent


def fixture(folder):
    """Provide numbered history, independent output and a byte-exact receipt."""
    tty.setraw(0)
    marker = folder / 'more'
    line = 0
    rate = 0

    def write(data):
        while data:
            data = data[os.write(1, data):]

    def append(count, tick):
        nonlocal line
        data = bytearray(b'\r\n')
        for _ in range(count):
            data += f'\033[32mP{line:06d}\033[0m 中文 e\u0301\033[8mHIDDEN_SECRET\033[0m\r\n'.encode()
            line += 1
        data += f'{folder.name} READY-{tick}-'.encode()
        write(memoryview(data))

    with (folder / 'received').open('xb', buffering=0) as log:
        append(430, 0)
        while True:
            if marker.exists():
                tick, rate = map(int, marker.read_text().split())
                marker.unlink()
                append(12, tick)
                started = time.monotonic()
                sent = 0
            pause = .08
            if rate:
                # Bound each chunk so the fixture continues reading input
                # between bursts. Never queue minutes of output after a stall.
                count = min(rate // 5, int((time.monotonic() - started) * rate) - sent)
                if count > 0:
                    write(''.join(f'\r\n\033[34mFLOW{tick}-{k:07d}\033[0m 正在输出 e\u0301'
                                  '\033[8mHIDDEN_SECRET\033[0m' for k in range(sent, sent + count)).encode())
                    sent += count
                pause = .04
            if select.select([0], [], [], pause)[0]:
                data = os.read(0, 4096)
                if not data:
                    return
                log.write(data)
                if rate and b'\x03' in data:
                    rate = 0
                    (folder / f'stream-{tick}').write_text(str(sent))
                    append(430, tick)


def swipe(page, cdp):
    box = page.locator('#screen').bounding_box()
    x = box['x'] + box['width'] * .5
    for i in range(10):
        point = dict(x=x, y=box['y'] + box['height'] * (.15 + i * .075))
        cdp.send('Input.dispatchTouchEvent', dict(type='touchMove' if i else 'touchStart',
                                                 touchPoints=[point]))
        page.wait_for_timeout(24)
    cdp.send('Input.dispatchTouchEvent', dict(type='touchEnd', touchPoints=[]))
    page.wait_for_timeout(160)


def stats(process):
    proc = Path('/proc') / str(process.pid)
    pss = re.search(r'^Pss:\s+(\d+)', (proc / 'smaps_rollup').read_text(), re.M)
    return dict(fd=len(list((proc / 'fd').iterdir())), pss_kib=int(pss[1]))


def exercise(*, binary, work, env, cleanup, relay, bookmark, wm, page, phone, spawn,
             cli, start, fixture_lib, lab, options, **_):
    stop = fixture_lib['stop']
    wait = fixture_lib['wait_for']
    locked = work / 'locked'
    entry = bookmark.removesuffix('/connect') + '/terminal/connect'
    assert urlsplit(entry).hostname == '127.0.0.1' and Path(env['XDG_RUNTIME_DIR']) == work
    api = phone().request
    apps = lab['APPS']
    runtime = work
    native = fixture_lib['FIXTURE']['LOCK']
    if options.jwm:
        wm = native['start_native_wm'](work, options.jwm.resolve(), env, spawn, wm)

    def assert_private_lock():
        lock_state = native['private_wm_request'](runtime, wm)
        assert lock_state['active'] and lock_state['kind'] == 'lock_screen'
        assert api.get(bookmark).status == 404

    errors = []
    def observe(current):
        current.on('pageerror', lambda e: errors.append(e.name))
        session = current.context.new_cdp_session(current)
        session.send('Performance.enable')
        return session

    if options.browser_away:
        page = phone(persistent=True)
    cdp = observe(page)

    def launch_apps(name):
        settings = SimpleNamespace(bin_dir=options.bin_dir, backend='x11',
                                   mode='shell' if options.codex else 'raw', tabs=False,
                                   aether_scrollback=options.aether_scrollback,
                                   netns=False, fixture_script=Path(__file__).resolve())
        h = lab['Harness'](work / name, settings, cleanup)
        local = h.env['studio']
        local.update(DISPLAY=env['DISPLAY'], XDG_RUNTIME_DIR=str(runtime))
        local.pop('XAUTHORITY', None)
        for app in apps:
            h.launch('studio', app)
        return h

    h = launch_apps('pty')
    fixture_lib['install_test_manager'](work)
    cli('enable', 'office', '--allow-input')
    desktop = start(b'Waiting for phone')
    access = [binary, 'terminal', 'access']
    invite = work / 'invitation'
    controller = spawn(*access, 'enable', '--name', 'studio', '--apps', 'all',
                       '--allow-input', '--allow-locked', '--pair-file', invite)
    wait('service start', (work / 'start-terminals').is_file, controller, relay, wm)

    def worker():
        if options.check_counts:
            return fixture_lib['notifying_worker'](access, env, work, cleanup)
        isolated = env.copy()
        isolated.pop('NOTIFY_SOCKET', None)
        proc = subprocess.Popen([*access, 'run'], env=isolated, cwd=work, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL)
        cleanup.callback(stop, proc)
        return proc

    daemon = worker()

    def check_tabs(count):
        def reported():
            state = fixture_lib['next_status'](daemon)
            if not state or state == 'Waiting for a terminal QR scan':
                return False
            assert re.fullmatch(r'(?:Waiting for terminal browser|Terminal browser connected) \| tabs=\d{1,3}', state)
            if state.endswith(f'tabs={count}'):
                (work / 'terminal-status').write_text(f'StatusText={state}\n')
                return True
            return False

        def query(*args):
            return subprocess.check_output([*access, *args], env=env, cwd=work, text=True, timeout=12)

        wait('real tab count', reported, daemon, desktop, wm)
        assert json.loads(query('status', '--json'))['tab_count'] == count
        label = f'已发现 {count} 个终端标签' if count else '尚未发现终端标签'
        assert label in query('status', '--zh') and label in query('check', '--zh')
        print('ok  aggregate count only, both local status and public check', count, flush=True)

    def connect(first=False, retry=False):
        if first:
            wait('invitation', invite.is_file, controller, daemon)
        wait('private bookmark', lambda: api.get(entry).status == 200, daemon, desktop)
        target = json.loads(invite.read_text())['url'] if first else entry
        invite.unlink(missing_ok=True)
        assert target.partition('#')[0] == entry
        with page.expect_response('**/terminal/pair') as response:
            if retry:
                page.tap('#retry')
            else:
                page.goto(target)
        assert response.value.status == 200 and page.url == entry
        auth = response.value.json()
        assert all(auth[k] for k in ('automatic', 'remembered', 'relayed', 'control', 'history'))
        if first:
            assert controller.wait(timeout=12) == 0 and (work / 'enabled').exists()
        page.locator('.session').nth(4).wait_for()
        assert page.locator('.session').count() == len(apps)
        for app in apps:
            assert str(h.apps['studio', app].pid) in tile(app).get_attribute('title')

    def tile(app):
        return page.locator('.session[data-machine="studio"]').filter(has_text=app)

    def transition(to_locked):
        nonlocal desktop
        if options.jwm:
            assert to_locked
            native['private_wm_request'](runtime, wm, lock=True)
        elif to_locked:
            locked.touch()
        else:
            locked.unlink()
        assert desktop.wait(timeout=12) != 0
        desktop = start(b'Locked' if to_locked else b'Waiting for phone')
        assert api.get(bookmark).status == (404 if to_locked else 200)
        assert daemon.poll() is None

    def background(seconds, app, latest, delayed):
        # Playwright emulates focus even in a background tab. Explicitly
        # deliver the BFCache events around a CDP freeze, with the original
        # wall clock and server timeouts, instead of assuming hidden=true.
        draft = 'do-not-send 仅作未发送草稿'
        page.fill('#text', draft)
        page.evaluate("window.dispatchEvent(new PageTransitionEvent('pagehide', {persisted:true}))")
        assert page.input_value('#text') == '' and not page.locator('#rows').text_content()
        calls = []

        def watch(request):
            op = urlsplit(request.url).path.split('/')[-1]
            if op in ('frame', 'list', 'history', 'input'):
                calls.append(op)

        page.on('request', watch)
        # A Ctrl+C has already reached its own PTY. Deliver the receipt
        # after pagehide and before freezing. It must not restart polling.
        (route, response), = delayed
        assert response.status == 200 and response.json()['status'] == 'accepted'
        route.fulfill(response=response)
        response.dispose()
        page.wait_for_timeout(200)
        assert not calls and not page.locator('#rows').text_content(), calls[:5]
        cdp.send('Page.setWebLifecycleState', {'state': 'frozen'})
        try:
            page.wait_for_timeout(round(seconds * 1000))
        finally:
            cdp.send('Page.setWebLifecycleState', {'state': 'active'})
        page.remove_listener('request', watch)
        assert not calls and not page.locator('#rows').text_content(), calls[:5]
        resumed = time.monotonic()
        page.bring_to_front()
        page.evaluate("window.dispatchEvent(new PageTransitionEvent('pageshow', {persisted:true}))")
        page.locator('#retry:visible, #live[data-state="ok"]:visible').first.wait_for()
        expired = page.locator('#retry').is_visible()
        if expired:
            assert page.locator('.session').count() == 0 and not page.locator('#rows').text_content()
            assert page.locator('#pair-form').is_hidden()
            with page.expect_response('**/terminal/pair') as response:
                page.tap('#retry')
            assert response.value.status == 200 and page.url == entry
            tile(app).tap()
        elif seconds > 92:
            raise AssertionError('The suspended terminal session did not reach its idle limit')
        page.locator('#live[data-state="ok"]').wait_for()
        page.locator('#rows').filter(has_text=latest).wait_for()
        assert page.locator('#text').is_hidden() and page.input_value('#text') == ''
        assert draft not in page.locator('body').text_content()
        assert page.locator('#arm').is_enabled()
        if options.jwm:
            assert_private_lock()
        print(json.dumps(dict(background_s=seconds, new_session=expired,
                              resume_ms=round(1000 * (time.monotonic() - resumed)))), flush=True)

    def finish():
        page.goto('about:blank')
        if options.check_counts:
            for count, app in enumerate(apps, 1):
                lab['stop'](h.apps['studio', app])
                check_tabs(len(apps) - count)
        if options.jwm:
            assert_private_lock()
            print('Native JWM XCB stayed locked through history, input and offline recovery on all five PTYs', flush=True)
        assert spawn(*access, 'forget').wait(timeout=12) == 0
        daemon.wait(timeout=12)
        if options.jwm:
            assert desktop.wait(timeout=12) != 0
            state = native['private_wm_request'](runtime, wm)
            assert state['active'] and state['kind'] == 'lock_screen'
        else:
            assert api.get(entry).status == 404 and api.get(bookmark).status == 200
        cli('disable')
        desktop.wait(timeout=12)

    expected = {app: b'' for app in apps}
    acknowledgements = []
    connect(first=True)
    if options.check_counts:
        check_tabs(len(apps))
    if options.pause_resume:
        # Stop just the terminal worker. Unlike a network failure, the
        # shared desktop remains up and can confirm the route is absent.
        for mode in ('live', 'history'):
            tile('frost').tap()
            page.locator('#live[data-state="ok"]').wait_for()
            page.locator('#rows').filter(has_text='frost READY-0-').wait_for()
            page.tap('#arm:enabled')
            page.tap('#sheet-body button.primary')
            page.fill('#text', 'discard this draft when paused')
            if mode == 'history':
                swipe(page, cdp)
                page.locator('#bottom').wait_for()
            assert page.locator('#rows').text_content()
            before = time.monotonic()
            assert spawn(*access, 'disable').wait(timeout=12) == 0
            daemon.wait(timeout=12)
            assert not (work / 'enabled').exists()
            assert api.get(entry).status == 404 and api.get(bookmark).status == 200
            page.locator('#retry:visible').wait_for(timeout=7000)
            ms = round(1000 * (time.monotonic() - before))
            assert '暂停或关闭' in page.inner_text('#intro')
            assert page.locator('.session').count() == 0 and not page.locator('#rows').text_content()
            assert page.input_value('#text') == '' and page.locator('#pair-form').is_hidden()
            with page.expect_response('**/terminal/challenge') as disabled:
                page.tap('#retry')
            assert disabled.value.status == 404
            page.locator('#intro').filter(has_text='暂停或关闭').wait_for()
            assert page.locator('#pair-form').is_hidden()
            marker = work / 'start-terminals'
            marker.unlink(missing_ok=True)
            resumed = spawn(*access, 'resume')
            wait('resume terminal worker', marker.is_file, resumed, desktop, relay, wm)
            daemon = worker()
            assert resumed.wait(timeout=12) == 0 and (work / 'enabled').exists()
            connect(retry=True)
            assert not invite.exists() and not page.input_value('#text')
            if options.check_counts:
                check_tabs(len(apps))
            assert all(not (h.path / 'studio' / app / 'received').read_bytes() for app in apps)
            print('ok  paused', mode, 'cleared view and draft in', ms,
                  'ms, same five PTYs after resume, no QR or input', flush=True)

    if options.fresh_login:
        # Keep the pairing profile and browser, but replace the private WM,
        # display, runtime sockets, services and every application process.
        previous = {process.pid for process in h.apps.values()}
        tile('frost').tap()
        page.locator('#live[data-state="ok"]').wait_for()
        page.tap('#arm:enabled')
        page.tap('#sheet-body button.primary')
        page.fill('#text', 'discard this draft on login')
        transition(True)
        assert_private_lock()
        stop(wm)
        assert desktop.wait(timeout=12) != 0
        stop(daemon)
        for process in h.apps.values():
            lab['stop'](process)
        page.goto('about:blank')
        runtime = work / 'next-login'
        runtime.mkdir(mode=0o700)
        server, display = native['launch']()
        cleanup.callback(stop, server)
        previous_display = env.pop('DISPLAY')
        assert display != previous_display
        env['XDG_RUNTIME_DIR'] = str(runtime)
        daemon = worker()
        wait('pre-login terminal worker', (runtime / 'jterm-remote-v1/frost.sock').is_socket, daemon)
        # No JWM exists yet. The desktop user service must not share anything.
        desktop = start(b'Waiting for unlocked JWM desktop')
        page.wait_for_timeout(2400)
        assert daemon.poll() is None and desktop.poll() is None
        address = urlsplit(entry)
        try:
            with socket.create_connection((address.hostname, address.port), timeout=1.2):
                raise AssertionError('The relay accepted a connection with no active desktop')
        except ConnectionRefusedError:
            pass
        print('ok  terminal worker ready before desktop, no JWM sharing before login', flush=True)
        env['DISPLAY'] = display
        wm = spawn(options.jwm.resolve(), '--backend', 'xcb')
        wait('new private login', (runtime / 'jwm-ipc.sock').is_socket, wm, timeout=45)
        assert not native['private_wm_request'](runtime, wm)['active']

        def connected():
            try:
                return api.get(entry, timeout=1400).status == 200
            except Exception:
                return False

        wait('desktop service after login', connected, desktop, daemon, wm)
        h = launch_apps('next-pty')
        assert previous.isdisjoint(process.pid for process in h.apps.values())
        connect()
        assert page.input_value('#text') == ''
        assert not invite.exists()
        if options.check_counts:
            check_tabs(len(apps))
        print('ok  new private login, original browser, brand-new runtime, five new PIDs, zero QR', flush=True)

    if options.codex:
        transition(True)
        assert_private_lock()
        codex = runpy.run_path(str(options.core_dir / 'scripts/native-terminal-phone-codex.py'))
        codex['exercise_browser'](h, page, tile, lambda: swipe(page, cdp), assert_private_lock,
                                  options, hold_session=cdp if options.codex_hold else None)
        assert not errors, errors
        finish()
        print('PASS  mobile viewport, native locked JWM, real Codex offline and real PTYs, all receipts verified',
              flush=True)
        return

    since = time.monotonic()
    print('One signed mobile browser, five live PTYs, shared loopback route', flush=True)
    for n in range(1, options.rounds + 1):
        for index, app in enumerate(apps):
            out = h.path / 'studio' / app
            report = out / 'received'
            tile(app).tap()
            page.locator('#live[data-state="ok"]').wait_for()
            rows = page.locator('#rows')
            rows.filter(has_text=f'{app} READY-{n-1}-').wait_for()
            assert 'HIDDEN_SECRET' not in rows.inner_text() and page.locator('#text').is_hidden()
            if index == 0 and (n == 1 or not options.jwm):
                transition(True)
            elif index == 4 and not options.jwm:
                transition(False)
            if options.jwm:
                assert_private_lock()
            if index == 2:
                page.context.set_offline(True)
                page.wait_for_timeout(1400)
                page.context.set_offline(False)
                page.locator('#live[data-state="ok"]').wait_for()
            # Drive Chromium's touch recognizer, including momentum and native scrolling.
            boundary = 430 + (442 if options.stream else 12) * (n - 1) - 96
            for _ in range(10):
                swipe(page, cdp)
                numbers = re.findall(r'P(\d{6})', rows.inner_text())
                if numbers and int(numbers[0]) < boundary:
                    break
            else:
                raise AssertionError((app, 'swipe did not fetch older rows'))
            page.locator('#bottom').wait_for()
            assert page.locator('#text').is_hidden() and 'HIDDEN_SECRET' not in rows.inner_text()
            marker = out / 'pending'
            marker.write_text(f'{n} {options.stream}')
            marker.replace(out / 'more')
            page.wait_for_timeout(options.settle_ms)
            latest = f'{app} READY-{n}-'
            running = f'FLOW{n}-' if options.stream else latest
            assert latest not in rows.inner_text() and running not in rows.inner_text()
            page.tap('#bottom')
            try:
                rows.filter(has_text=running).wait_for(timeout=4500)
            except Exception:
                print(dict(app=app, tick=n, pending=(out / 'more').exists(),
                           live=page.locator('#live').text_content(),
                           bottom=page.locator('#bottom').is_visible(),
                           tail=rows.inner_text()[-94:]), flush=True)
                raise
            page.tap('#arm:enabled')
            page.tap('#sheet-body button.primary')
            message = f'手机测试 {n} · {app} 中文🌍'
            page.fill('#text', message)
            if options.chords:
                page.tap('#chord-open:enabled')
                page.tap('#modifiers [data-mod="shift"]')
                page.tap('#chord-keys [data-chord="left"]:enabled')
                page.tap('#modifiers [data-mod="ctrl"]:enabled')
                page.tap('#chord-pages [data-page="letters"]')
                page.tap('#chord-keys [data-chord="p"]:enabled')
                page.wait_for_selector('#chord-keys button:enabled')
                page.tap('#chord-close')
                assert page.input_value('#text') == message
                expected[app] += b'\x1b[1;2D\x10'
                wait('PTY Shift+Left, Ctrl+P', lambda: report.read_bytes() == expected[app], daemon)
            if options.stream:
                if options.hold:
                    page.wait_for_timeout(round(1000 * options.hold))
                assert page.input_value('#text') == message
                assert 'HIDDEN_SECRET' not in rows.inner_text()
                assert running in rows.inner_text()
            t0 = time.monotonic()
            with page.expect_response('**/terminal/input') as sent:
                page.tap('#send:enabled')
            assert sent.value.status == 200 and sent.value.json()['status'] == 'accepted'
            acknowledgements.append(round(1000 * (time.monotonic() - t0)))
            expected[app] += message.encode() + b'\r'
            wait('PTY text', lambda: report.read_bytes() == expected[app], daemon)
            switch_away = app == 'frost' and options.background
            delayed = []
            if switch_away:
                page.route('**/terminal/input', lambda route: delayed.append((route, route.fetch())), times=1)
            interrupt = time.monotonic()
            page.tap('#keys button[data-key="ctrl_c"]:enabled')
            expected[app] += b'\x03'
            wait('PTY Ctrl+C', lambda: report.read_bytes() == expected[app], daemon)
            delivery = round(1000 * (time.monotonic() - interrupt))
            if options.jwm:
                assert_private_lock()
            if switch_away:
                background(options.background[(n - 1) % len(options.background)], app, latest, delayed)
            if options.stream:
                rows.filter(has_text=latest).wait_for(timeout=4500)
                amount = int((out / f'stream-{n}').read_text())
                assert amount > 0 and 'HIDDEN_SECRET' not in rows.inner_text()
                print(json.dumps(dict(app=app, stream_rows=amount,
                      input_ms=acknowledgements[-1], interrupt_ms=delivery)), flush=True)
            elif options.hold:
                page.wait_for_timeout(round(1000 * options.hold))
            assert not errors, errors
            page.tap('#back')
            page.locator('.session').first.wait_for()
            for other in apps:
                assert (h.path / 'studio' / other / 'received').read_bytes() == expected[other], other
        perf = cdp.send('Performance.getMetrics')['metrics']
        heap = next(v['value'] for v in perf if v['name'] == 'JSHeapUsedSize')
        print(json.dumps(dict(round=n, elapsed_s=round(time.monotonic() - since),
             writes=n * len(apps) * (4 if options.chords else 2), browser_heap_mib=round(heap / 2**20, 1),
             worker=stats(daemon), relay=stats(relay),
             tap_median_ms=statistics.median(acknowledgements[-5:]))), flush=True)
        if n == 1 and options.browser_away:
            page.context.close()
            idle = time.monotonic()
            print('Closed temporary mobile browser, no saved page or exported storage', flush=True)
            while (remaining := idle + options.browser_away - time.monotonic()) > 0:
                try:
                    daemon.wait(timeout=min(remaining, 300))
                except subprocess.TimeoutExpired:
                    pass
                assert all(proc.poll() is None for proc in (daemon, desktop, wm, relay))
                for other in apps:
                    assert (h.path / 'studio' / other / 'received').read_bytes() == expected[other]
                if options.jwm:
                    state = native['private_wm_request'](runtime, wm)
                    assert state['active'] and state['kind'] == 'lock_screen'
                print(json.dumps(dict(browser_closed_s=round(time.monotonic() - idle),
                      worker=stats(daemon), relay=stats(relay))), flush=True)
            resume = time.monotonic()
            page = phone(persistent=True)
            cdp = observe(page)
            connect()
            print('Reopened test browser and connected by bookmark without QR in',
                  round(1000 * (time.monotonic() - resume)), 'ms', flush=True)
        elif n == 1 or n % options.restart_every == 0:
            stop(daemon)
            if options.jwm:
                # The locked relay must retire when the only approved
                # terminal worker disappears, even during a service restart.
                assert desktop.wait(timeout=12) != 0
            daemon = worker()
            if options.jwm:
                desktop = start(b'Locked')
            connect()
            if options.check_counts:
                check_tabs(len(apps))
            if options.jwm:
                assert_private_lock()
            print('Worker restarted, original bookmark reopened without QR', flush=True)

    finish()
    timings = sorted(acknowledgements)
    print(f'PASS {options.rounds} rounds, {len(timings) * (4 if options.chords else 2)} exact inputs, '
          f'tap p50/p95 {statistics.median(timings)}/{timings[(len(timings)*95-1)//100]} ms',
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', required=True, type=Path)
    parser.add_argument('--core-dir', type=Path, default=HERE.parents[1] / 'jterm_core')
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--jwm', type=Path, help='lock a private Xvfb with this JWM binary and keep it locked')
    parser.add_argument('--fresh-login', action='store_true',
                        help='sign in again on another private Xvfb using the saved browser (requires --jwm)')
    parser.add_argument('--pause-resume', action='store_true',
                        help='pause sharing with a live draft and again while reading history')
    parser.add_argument('--check-counts', action='store_true',
                        help='close each test PTY in turn and check the local and relay status')
    parser.add_argument('--codex', type=Path, help='local Codex executable, tested offline in private PTYs')
    parser.add_argument('--codex-view', choices=('fullscreen', 'inline', 'legacy-frost'))
    parser.add_argument('--codex-hold', action='store_true',
                        help='touch and hold the page keys in a full-screen Codex session')
    parser.add_argument('--codex-swipe', nargs='?', const='raw', choices=('raw', 'wrap'),
                        help='swipe full-screen Codex both ways in the original grid or mixed-height wrapped output')
    parser.add_argument('--codex-activity', action='store_true',
                        help='tap native or inline activity groups, submit a multiline prompt and open /')
    parser.add_argument('--codex-lines', type=int, help='numbered response lines, 180 to 512')
    parser.add_argument('--aether-scrollback', type=int,
                        help='physical rows kept by the private Aether fixture, e.g. 4096 for long wrapped replies')
    parser.add_argument('--rounds', type=int, default=1)
    parser.add_argument('--chords', action='store_true', help='tap Shift+Left and Ctrl+P on each real PTY')
    parser.add_argument('--hold', type=float, default=0, help='seconds to keep each live pane open')
    parser.add_argument('--stream', type=int, default=0, metavar='LINES_PER_SEC',
                        help='produce 25–5000 lines/second under the draft until Ctrl+C')
    parser.add_argument('--background', type=float, action='append', metavar='SECONDS',
                        help='simulate a mobile app switch on Frost each round using real elapsed time')
    parser.add_argument('--settle-ms', type=int, default=200, help='pause before tapping return to live')
    parser.add_argument('--restart-every', type=int, default=10)
    parser.add_argument('--browser-away', type=float, default=0, metavar='SECONDS',
                        help='close Chromium after round one and reopen its test profile after a wait')
    args = parser.parse_args()
    if args.aether_scrollback is not None and not 0 <= args.aether_scrollback <= 65536:
        parser.error('--aether-scrollback must be 0–65536 physical rows')
    if args.codex:
        if not __debug__ or not args.codex.is_file() or not args.jwm:
            parser.error('--codex needs a local executable, --jwm and test assertions')
        if args.rounds != 1 or args.stream or args.background or args.hold or args.browser_away or args.pause_resume:
            parser.error('run the offline Codex test separately from streaming, pause and idle tests')
        if args.codex_lines is not None and not 180 <= args.codex_lines <= 512:
            parser.error('--codex-lines must be 180–512')
        args.codex_view = args.codex_view or 'fullscreen'
        if args.codex_hold and args.codex_view != 'fullscreen':
            parser.error('--codex-hold requires a current full-screen Codex session')
        if args.codex_swipe and (args.codex_hold or args.codex_view != 'fullscreen'):
            parser.error('--codex-swipe requires full-screen Codex without --codex-hold')
        if args.codex_activity and (args.codex_hold or args.codex_swipe or args.codex_view == 'legacy-frost'):
            parser.error('--codex-activity requires a separate current CLI session')
        args.codex_lines = args.codex_lines or 210
        # Isolate all processes before starting the private WM and CLI. An
        # existing test network namespace can be reused only with loopback.
        if os.getpid() != 1:
            os.execvp('unshare', ['unshare', '--user', '--map-current-user', '--keep-caps',
                                  '--net', '--pid', '--fork', '--mount-proc', 'sh', '-ec',
                                  'ip link set lo up; exec "$@"', 'sh', sys.executable, '-Bu', *sys.argv])
        if {device for _, device in socket.if_nameindex()} != {'lo'}:
            parser.error('the offline CLI requires a private loopback-only namespace')
    elif args.codex_view or args.codex_lines is not None or args.codex_hold or args.codex_swipe or args.codex_activity:
        parser.error('pass --codex PATH with the Codex test options')
    if args.fresh_login and not args.jwm:
        parser.error('--fresh-login requires --jwm in a private test session')
    if args.browser_away and (not 0 < args.browser_away <= 14400 or args.rounds < 2):
        parser.error('--browser-away requires 2+ rounds and up to 4 hours')
    if args.stream and not 25 <= args.stream <= 5000:
        parser.error('--stream must be 25–5000 lines/second')
    if not __debug__ or min(args.rounds, args.restart_every) < 1 or not 0 <= args.hold <= 60:
        parser.error('use assertions, positive rounds and a hold between 0 and 60 seconds')
    if any(not 0 < seconds <= 3600 for seconds in args.background or []):
        parser.error('each background duration must be positive and at most one hour')
    args.bin_dir = args.bin_dir.resolve()
    access = runpy.run_path(str(HERE / 'test-remote-terminal-access.py'))
    lab = runpy.run_path(str(args.core_dir / 'scripts/native-terminal-remote-smoke.py'))
    callback = partial(exercise, fixture_lib=access, lab=lab, options=args)
    # On a 1280x800 desktop JWM can tile the fifth PTY down to 17x7. In
    # Fullscreen loses the last output and inline can only draw two blank
    # composer rows. Pasting requires a visible prompt with a cursor. Keep
    # the tiny desktop for the separate inline scrollback and legacy checks.
    needs_composer = args.codex_view == 'fullscreen' or args.codex_activity
    geometry = '2560x1440x24' if args.codex and needs_composer else None
    with tempfile.TemporaryDirectory(prefix='jtp-', dir='/tmp') as tmp:
        access['FIXTURE']['LOCK']['run'](args.bin_dir / 'jwm-remote', Path(tmp), None,
            terminal_test=callback, relay_binary=args.relay_binary.resolve() if args.relay_binary else None,
            pin_test_certificate=bool(args.browser_away), geometry=geometry)


if __name__ == '__main__':
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == '--fixture':
        fixture(Path(sys.argv[2]))
    else:
        main()
