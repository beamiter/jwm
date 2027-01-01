#!/usr/bin/env python3
"""Check shared desktop and terminal access on one private loopback phone port.

Uses the private Xvfb, WM, Chromium browser and fake systemctl from
test-remote-phone-lock.py. All five PTY adapters are fixtures. They accept
only synthetic input and never run a shell or open a user's terminal.
For a repeatable relay refill check, run --cold-starts 6 in a private
network namespace with 45ms one-way delay and a 3Mbit/s rate on loopback.
This script never changes network settings.
"""
import argparse
import gzip
import http.client
from itertools import count
import json
import os
from pathlib import Path
import runpy
import signal
import socket
import ssl
import tempfile
import threading
import time
from urllib.parse import urlsplit

LOCK = runpy.run_path(str(Path(__file__).with_name('test-remote-phone-lock.py')))
stop, wait_for = LOCK['stop'], LOCK['wait_for']
APPS = ('aether', 'anvil', 'ember', 'forge', 'frost')


def adapter(stream, app, writes, frames, on_read=None):
    """Implement just the local broker's catalog, read, page and write calls."""
    pane = dict(id=f'{APPS.index(app) + 1:032x}', app=app, pid=os.getpid(), number=1,
                label=app, writable=True)
    with stream.makefile('rb') as reader:
        while size := reader.read(4):
            request = json.loads(reader.read(int.from_bytes(size, 'big')))
            op = request['op']
            if op == 'list' or not request['pane']:
                reply = dict(status='catalog', panes=[pane])
            elif op == 'read':
                if on_read:
                    on_read()
                revision = f'{frames[app]:016x}'
                text = app if not frames[app] else f'{app}-{frames[app]}'
                reply = dict(status='frame', frame=dict(rows=[[[text, -1, -1, 0]]], cols=80,
                             history=0, alternate=False, generation=1, writable=True,
                             revision=revision, clipped=False, history_cursor='older'))
                if request.get('known') == revision:
                    reply = dict(status='unchanged')
            elif op == 'history':
                reply = dict(status='history', rows=[[['older ' + app, -1, -1, 0]]],
                             cols=80, clipped=False, cursor='')
            else:
                assert op == 'write' and request['pane'] == pane['id']
                writes.append((app, request['input']))
                reply = dict(status='accepted')
            data = json.dumps(reply).encode()
            stream.sendall(len(data).to_bytes(4, 'big') + data)


def cold_starts(count, *, binary, work, cli, start, spawn, bookmark, phone, compare, **kwargs):
    """Open the phone page immediately after route registration, before prewarming."""
    origin = bookmark.removesuffix('/connect')
    required = {'/terminal/' + name for name in
                ('connect', 'terminal.css', 'terminal.js', 'challenge')}
    loaded = set()
    payload = {}
    coding = set()
    page = phone()

    def observe(response):
        if response.status == 200 and response.url.startswith(origin + '/terminal/'):
            path = urlsplit(response.url).path
            loaded.add(path)
            if path in required and path != '/terminal/challenge':
                payload[path] = int(response.headers['content-length'])
                coding.add(response.headers.get('content-encoding', 'identity'))

    page.on('response', observe)
    if compare:
        session = page.context.new_cdp_session(page)
        session.send('Network.enable')
        count *= 2
    cli('enable', 'office')
    for i in range(count):
        if compare:
            session.send('Network.setAcceptedEncodings', {'encodings': ['gzip'] if i % 2 else []})
        worker = start(b'Waiting for phone')
        ticket = work / f'cold-{i}.json'
        terminals = spawn(binary, 'terminal', 'serve', '--via-phone', '--name', 'office',
                          '--apps', 'all', '--pair-file', ticket)
        wait_for('private temporary invitation', ticket.exists, terminals, worker)
        loaded.clear()
        payload.clear()
        coding.clear()
        begin = time.monotonic()
        opened = page.goto(origin + '/terminal/connect', timeout=45000 if compare else 16000)
        assert opened.status == 200, ('invitation published before route was ready', opened.status)
        page.wait_for_selector('#pin:visible')
        assert not required - loaded, ('missing cold-start resources', required - loaded)
        if compare:
            assert coding == ({'gzip'} if i % 2 else {'identity'}), coding
        print(f'Cold start {i + 1}/{count} loaded in {time.monotonic() - begin:.2f}s '
              f'({sum(payload.values())} static bytes, {sorted(coding)})', flush=True)
        page.goto('about:blank')
        stop(terminals)
        stop(worker)
        ticket.unlink()
    cli('disable')
    page.close()


def private_connection(work, origin):
    """Make independent connections pinned to this test's local TLS certificate."""
    host = urlsplit(origin)
    assert host.hostname == '127.0.0.1' and host.port
    tls, = (work / 'config/jwm/remote/phones').glob('*/tls-*.json')
    cert = bytes(json.loads(tls.read_text())['certificate'])
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cadata=cert)

    def connect():
        return http.client.HTTPSConnection(host.hostname, host.port, timeout=8, context=context)

    return connect


def check_assets(work, origin, fast_loopback):
    """Use a raw HTTP client so the library cannot add gzip or decode it for us."""
    connect = private_connection(work, origin)

    def fetch(path, offer):
        conn = connect()
        try:
            conn.putrequest('GET', path, skip_accept_encoding=True)
            if offer:
                conn.putheader('Accept-Encoding', offer)
            conn.endheaders()
            response = conn.getresponse()
            assert response.status == 200 and response.getheader('Cache-Control') == 'no-store'
            assert response.getheader('Connection') == 'close'
            data = response.read()
            assert int(response.getheader('Content-Length')) == len(data)
            return response, data
        finally:
            conn.close()

    plain_total = compressed_total = 0
    for name in ('connect', 'terminal.js', 'terminal.css'):
        path = '/terminal/' + name
        old, plain = fetch(path, None)
        disabled, unchanged = fetch(path, 'br, gzip;q=0')
        current, compressed = fetch(path, 'gzip, deflate, br')
        for variant in (old, disabled, current):
            assert variant.getheader('Vary') == 'Accept-Encoding'
        assert not old.getheader('Content-Encoding') and not disabled.getheader('Content-Encoding')
        assert current.getheader('Content-Encoding') == 'gzip'
        assert plain == unchanged == gzip.decompress(compressed)
        plain_total += len(plain)
        compressed_total += len(compressed)
    assert compressed_total < plain_total
    for path in ('/terminal/app.webmanifest', '/terminal/icon.svg', '/connect'):
        other, _ = fetch(path, 'gzip')
        assert not other.getheader('Content-Encoding')
    print(f'Static assets verified byte for byte, {plain_total} to {compressed_total} bytes', flush=True)

    if not fast_loopback:
        return

    def request(conn, prefix='', *, status=200, keep=False, **extra):
        headers = {'Connection': 'keep-alive', 'Accept-Encoding': 'gzip', **extra}
        conn.request('GET', '/terminal/' + (prefix or 'connect'), headers=headers)
        response = conn.getresponse()
        response.read()
        assert response.status == status
        assert response.getheader('Connection') == ('keep-alive' if keep else 'close')

    # A spare connection can serve one more request. It cannot consume another
    # reusable slot, survive a second document or bypass a new origin check.
    first = connect()
    request(first, keep=True)
    stream = first.sock
    request(connect())
    assert first.sock is stream
    request(first, 'terminal.css')
    assert first.sock is None
    again = connect()
    request(again, keep=True)
    request(again, 'terminal.css', status=403, Origin='https://other.invalid')
    unused = connect()
    request(unused, keep=True)
    unused.sock.settimeout(3)
    assert unused.sock.recv(1) == b''
    unused.close()
    print('Only one extra resource used the idle connection, origin checked again', flush=True)


def slow_monitor(work, terminals, pin, post):
    """A new WM check for every call, with no second idle check between them."""
    events = work / f'slow-monitor-{terminals.pid}'
    events.touch()
    post('/terminal/challenge')  # synchronize after any pending idle poll
    checked = len(events.read_text().splitlines())
    assert checked > 0
    token = None

    def observed(path, body=None):
        nonlocal checked
        begin = time.monotonic_ns()
        result = post('/terminal/' + path, body, token)
        end = time.monotonic_ns()
        records = events.read_text().splitlines()
        assert len(records) == checked + 1, (path, 'unexpected extra or missing lock check')
        started, answered = map(int, records[-1].split())
        assert begin <= started < answered <= end, (path, 'stale lock check')
        checked += 1
        print(f'Fresh lock check for /{path} in {(end - begin) / 1e6:.0f}ms', flush=True)
        return result

    with socket.socket(socket.AF_UNIX) as stream:
        stream.connect(str(work / 'jterm-remote-v1/frost.sock'))
        writes = []
        threading.Thread(target=adapter, args=(stream, 'frost', writes, {'frost': 0}),
                         daemon=True).start()
        auth = observed('pair', {'pin': pin})
        token = auth['token']
        pane, = observed('list')['machines'][0]['panes']
        target = dict(machine='temporary', pane=pane['id'], view=1)
        frame = observed('frame', target)['frame']
        page = dict(**target, generation=frame['generation'], cursor=frame['history_cursor'])
        assert observed('history', page)['status'] == 'history'
        target['view'] = 2
        frame = observed('frame', target)['frame']
        text = dict(kind='text', text='fixture', submit=False)
        write = dict(**target, generation=frame['generation'], seq=1, input=text)
        assert observed('input', write)['status'] == 'accepted'
        assert writes == [('frost', text)]
    events.unlink()
    return auth


def shared(*, binary, work, cleanup, relay, key, addr, bookmark, wm, page, phone,
           spawn, cli, scan, start, identity, cycles, suspend, expiry, relay_binary,
           slow_lock, renewals=1, **kwargs):
    origin = bookmark.removesuffix('/connect')
    entry = origin + '/terminal/connect'
    browser = phone()
    api = browser.request
    locked = work / 'locked'
    writes = []
    frames = dict.fromkeys(APPS, 0)

    def post(path, body=None, token=None, expected=200, **extra):
        headers = {'Origin': origin, 'Content-Type': 'application/json', **extra}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        response = api.post(origin + path, headers=headers, data=body)
        assert response.status == expected, (path, response.status, expected)
        if expected == 200:
            return response.json()

    def authenticate(url):
        with page.expect_response('**/terminal/pair') as response:
            page.goto(url)
        assert response.value.status == 200
        auth = response.value.json()
        assert auth['remembered'] and auth['relayed'] and auth['history'] and auth['control']
        assert page.url == entry
        page.goto('about:blank')
        return auth['token']

    def desktop(expected, control=True, terminal_available=False):
        with page.expect_response(origin + '/pair') as response:
            page.goto(bookmark)
        assert response.value.status == expected, response.value.status
        if expected == 200:
            page.wait_for_selector('body[data-state="connected"]')
            login = response.value.json()
            assert login['allow_input'] == control
            assert login.get('terminal_available', False) is terminal_available
            expected_link = '/terminal/connect' if terminal_available else None
            assert page.get_attribute('#open-terminal', 'href') == expected_link
            return login['token']
        page.goto('about:blank')

    def leave_desktop():
        with page.expect_response(origin + '/disconnect'):
            page.click('#disconnect')
        page.goto('about:blank')

    args = [binary, 'terminal', 'serve', '--via-phone', '--name', 'office', '--apps', 'all',
            '--allow-input', '--remember', '--allow-locked', '--gui']
    cli('enable', 'office', '--allow-input')
    worker = start(b'Waiting for phone')
    assert browser.goto(entry).status == 404
    assert browser.get_attribute('a', 'href') == '/terminal/connect'
    post('/terminal/challenge', expected=404)

    # Disjoint sets of local adapters still need the same public phone route.
    # A competing owner must fail before it creates an unusable invitation.
    initial, duplicate = work / 'first.json', work / 'second.json'
    first = spawn(binary, 'terminal', 'serve', '--via-phone', '--name', 'first',
                  '--apps', 'frost', '--pair-file', initial)
    wait_for('first terminal route', initial.exists, first, worker)
    second = spawn(binary, 'terminal', 'serve', '--via-phone', '--name', 'second',
                   '--apps', 'ember', '--pair-file', duplicate)
    assert second.wait(timeout=8) != 0 and not duplicate.exists()
    check_assets(work, origin, slow_lock)
    assert api.get(entry).status == 200
    stop(first)
    initial.unlink()
    assert api.get(entry).status == 404
    desktop(200)
    # A desktop which is already capturing cannot watch the new invitation.
    assert spawn(*args).wait(timeout=8) != 0
    leave_desktop()
    terminals = spawn(*args)
    url = wait_for('private terminal QR', lambda: scan('JTerm Remote'), terminals, worker)
    assert url.startswith(entry + '#pair=')
    assert api.get(entry + '/', max_redirects=0).status == 308
    with browser.expect_response('**/terminal/challenge') as challenge:
        browser.tap('a')
    assert not challenge.value.json()['enrolled']
    browser.goto('about:blank')
    for app in APPS:
        stream = cleanup.enter_context(socket.socket(socket.AF_UNIX))
        stream.connect(str(work / 'jterm-remote-v1' / f'{app}.sock'))
        threading.Thread(target=adapter, args=(stream, app, writes, frames), daemon=True).start()
    desktop(409)
    assert post('/challenge')['machine'] != post('/terminal/challenge')['machine']
    token = authenticate(url)
    desktop_token = desktop(200, terminal_available=True)
    post('/terminal/list', token=desktop_token, expected=401)
    post('/frame', token=token, expected=401)
    post('/terminal/lock-keys', [], token, 404)
    post('/terminal/clipboard', {}, token, 404)
    print('Independent QR, browser grants and desktop capture on one TLS port', flush=True)

    def complete():
        data = post('/terminal/list', token=token, **{'X-JTerm-Catalog': '0'})
        return data if len(data['machines'][0]['panes']) == len(APPS) else None

    listing = wait_for('five terminal fixtures', complete, terminals, worker, wm)
    post('/terminal/list', token=token, expected=204,
         **{'X-JTerm-Catalog': str(listing['revision'])})
    panes = {p['app']: p['id'] for p in listing['machines'][0]['panes']}
    assert sorted(panes) == list(APPS)
    view = 0
    seq = count(1)

    def frame(app):
        nonlocal view
        view += 1
        query = dict(machine='office', pane=panes[app], view=view)
        result = post('/terminal/frame', query, token)['frame']
        assert result['rows'][0][0][0] == app
        return dict(**query, generation=result['generation'])

    def packet(target):
        return dict(**target, seq=next(seq), input=dict(kind='text', text='手机实测', submit=False))

    def submit(target):
        body = packet(target)
        assert post('/terminal/input', body, token)['status'] == 'accepted'
        post('/terminal/input', body, token, 409)

    for app in APPS:
        query = frame(app)
        result = post('/terminal/history', dict(**query, cursor='older'), token)
        assert result['status'] == 'history' and result['rows'][0][0][0] == 'older ' + app
        post('/terminal/input', packet(query), token, 409)
    submit(frame('frost'))
    old = frame('anvil')
    assert [app for app, _ in writes] == ['frost']
    assert page.is_visible('body[data-state="connected"] #remote')
    leave_desktop()
    print('Five terminal catalogs, frames, history and one-shot input passed', flush=True)

    # Model systemd Restart=on-failure without touching the actual user manager.
    locked.touch()
    assert worker.wait(timeout=12) != 0
    worker = start(b'Locked')
    assert api.get(bookmark).status == 404
    for path in ('/challenge', '/frame', '/pair', '/lock-keys', '/input', '/clipboard'):
        post(path, token=desktop_token, expected=404)
    assert post('/terminal/challenge')['enrolled']
    browser.goto(entry)
    browser.wait_for_selector('#retry')
    assert browser.is_hidden('#workspace') and browser.is_hidden('#terminal')
    assert browser.is_hidden('#pin') and browser.locator('.session').count() == 0
    with browser.expect_response('**/terminal/challenge'):
        browser.tap('#retry')
    browser.wait_for_selector('#retry')
    assert browser.is_hidden('#workspace') and browser.locator('.session').count() == 0
    browser.goto('about:blank')
    post('/terminal/pair', {'pin': '00000000'}, expected=409)
    post('/terminal/input', packet(old), token, 409)
    retired = {k: v for k, v in old.items() if k != 'generation'}
    assert post('/terminal/frame', retired, token) == {'status': 'gone', 'retry_view': True}
    assert post('/terminal/frame', retired, token) == {'status': 'gone'}
    assert post('/terminal/history', dict(**old, cursor='older'), token) == {'status': 'gone'}
    previous = token
    token = authenticate(entry)
    post('/terminal/list', token=previous, expected=401)
    post('/terminal/input', packet(old), previous, 401)
    submit(frame('anvil'))
    assert locked.exists()
    print('Locked desktop unavailable, paired terminals resumed without any new QR', flush=True)

    # The locked worker reconnects the very same relay without a service restart.
    old = frame('ember')
    stop(relay)
    def relaunch():
        return spawn(relay_binary, 'relay', '--listen', addr, '--relay-key-file', key,
                     '--phone-id', 'office', '--phone-listen', urlsplit(origin).netloc)

    relay = relaunch()

    def back():
        try:
            return api.get(entry, timeout=1000).status == 200
        except Exception:
            return False

    wait_for('same locked endpoint after relay restart', back, worker, terminals, relay, timeout=30)
    post('/terminal/input', packet(old), token, 409)
    submit(frame('ember'))
    assert locked.exists()
    assert api.get(bookmark).status == 404
    locked.unlink()
    assert worker.wait(timeout=12) != 0
    worker = start(b'Waiting for phone')
    desktop(200, terminal_available=True)
    submit(frame('forge'))
    leave_desktop()
    assert [app for app, _ in writes] == ['frost', 'anvil', 'ember', 'forge']
    print('Relay restart and unlock retired old input without losing the pairing', flush=True)

    if cycles or suspend or expiry:
        # Leave the same tab open. Verify fresh terminal output instead of
        # merely accepting a previous frame or a cached status message.
        with page.expect_response('**/terminal/pair') as response:
            page.goto(entry)
        auth = response.value.json()
        authorized = time.monotonic()
        expected_writes = list(writes)
        page_started = page.evaluate('performance.timeOrigin')
        pane = f'.session[data-pane="{panes["frost"]}"]'
        page.tap(pane)
        page.wait_for_selector('#live[data-state="ok"]')

        def arm():
            page.tap('#arm:enabled')
            page.tap('#sheet-body button.primary')
            page.wait_for_selector('#text')

        def resumed(reason):
            nonlocal worker
            begin = time.monotonic()
            frames['frost'] += 1
            marker = f'frost-{frames["frost"]}'

            def fresh():
                nonlocal worker
                if worker.poll() is not None:
                    assert worker.returncode != 0
                    worker = start(b'Locked' if locked.exists() else b'Waiting for phone')
                return (page.is_visible('#live[data-state="ok"]') and
                        page.is_visible('#arm:enabled') and marker in page.inner_text('#rows'))

            wait_for(reason, fresh, wm, relay, terminals, timeout=30)
            assert page.url == entry and not page.is_visible('#text')
            assert writes == expected_writes
            assert page.evaluate('performance.timeOrigin') == page_started
            print(f'{reason} resumed in {time.monotonic() - begin:.2f}s', flush=True)

        for _ in range(cycles):
            arm()
            locked.touch()
            assert worker.wait(timeout=12) != 0
            worker = start(b'Locked')
            resumed('Lock')
            arm()
            stop(relay)
            page.wait_for_selector('#live[data-state="bad"]')
            relay = relaunch()
            resumed('Relay replacement while locked')
            arm()
            locked.unlink()
            assert worker.wait(timeout=12) != 0
            worker = start(b'Waiting for phone')
            resumed('Unlock')
            arm()
            page.context.set_offline(True)
            page.wait_for_selector('#live[data-state="bad"]')
            page.context.set_offline(False)
            resumed('Browser network switch')

        if cycles:
            arm()
            # Pause only the private fixture processes. The browser stays
            # online until the request reaches its real network deadline.
            stalled = (worker, terminals, relay)
            for proc in stalled:
                proc.send_signal(signal.SIGSTOP)
            try:
                page.wait_for_selector('#live[data-state="bad"]', timeout=15000)
                page.wait_for_timeout(3000)
            finally:
                for proc in stalled:
                    proc.send_signal(signal.SIGCONT)
            resumed('Stalled desktop and relay')

        if suspend:
            # Pause the computer but leave the independent relay running.
            # A pause >18s exceeds its heartbeat window. On resumption an
            # old TCP connection may be half-open or already retired.
            for mode in ('unlocked', 'locked'):
                if mode == 'locked':
                    locked.touch()
                    assert worker.wait(timeout=12) != 0
                    worker = start(b'Locked')
                    resumed('Lock before simulated suspend')
                arm()
                worker.send_signal(signal.SIGSTOP)
                terminals.send_signal(signal.SIGSTOP)
                try:
                    page.wait_for_timeout(suspend * 1000)
                    assert page.is_visible('#live[data-state="bad"]')
                finally:
                    terminals.send_signal(signal.SIGCONT)
                    worker.send_signal(signal.SIGCONT)
                resumed(f'{suspend}s simulated suspend ({mode})')
            locked.unlink()
            assert worker.wait(timeout=12) != 0
            worker = start(b'Waiting for phone')
            resumed('Unlock after simulated suspend')

        def handoff(index):
            """Send a unique marker once, then switch networks during an owner transition."""
            nonlocal worker, relay
            arm()
            if page.get_attribute('#submit-mode', 'aria-pressed') == 'true':
                page.tap('#submit-mode')
            text = f'mobile handoff {index + 1}'
            page.fill('#text', text)
            with page.expect_response('**/terminal/input') as sent:
                page.tap('#send')
            assert sent.value.json()['status'] == 'accepted'
            expected_writes.append(('frost', dict(kind='text', text=text, submit=False)))
            assert writes == expected_writes
            delay = (2, 7, 18, 35, 60, 8, 42, 70)[index % 8]
            begin = time.monotonic()
            page.context.set_offline(True)
            try:
                page.wait_for_selector('#live[data-state="bad"]')
                lock_now = index % 4 in (1, 2)
                if lock_now != locked.exists():
                    locked.touch() if lock_now else locked.unlink()
                    assert worker.wait(timeout=12) != 0
                    worker = start(b'Locked' if lock_now else b'Waiting for phone')
                if index % 4 == 2:
                    stop(relay)
                    relay = relaunch()
                    wait_for('locked relay recovery', back, worker, terminals, relay, timeout=30)
                if lock_now:
                    assert api.get(bookmark).status == 404
                page.wait_for_timeout(max(0, delay - (time.monotonic() - begin)) * 1000)
            finally:
                page.context.set_offline(False)
            mode = 'locked' if lock_now else 'unlocked'
            resumed(f'Round {index + 1}, {delay}s offline, {mode}')

        for round_id in range(renewals if expiry else 0):
            if renewals > 1:
                handoff(round_id)
            offline = expiry == 'idle'
            seconds = auth['idle' if offline else 'lifetime']
            if offline:
                page.context.set_offline(True)
                authorized = time.monotonic()
            print(f'Waiting for actual {expiry} timeout ({seconds}s)', flush=True)
            report = 60
            while not page.is_visible('#retry'):
                elapsed = time.monotonic() - authorized
                assert elapsed < seconds + 15
                if report <= elapsed and report < seconds - 10:
                    assert terminals.poll() is None and worker.poll() is None
                    assert page.is_visible('#terminal') and page.url == entry
                    assert writes == expected_writes
                    if renewals > 1 and not offline:
                        frames['frost'] += 1
                        marker = f'frost-{frames["frost"]}'
                        wait_for('new terminal output', lambda: marker in page.inner_text('#rows'),
                                 terminals, worker, relay, timeout=10)
                    print(f'{expiry} session observed for {elapsed:.0f}s', flush=True)
                    report += 60
                page.wait_for_timeout(1000)
            assert time.monotonic() - authorized >= seconds - 5
            assert page.is_hidden('#terminal')
            if offline:
                page.context.set_offline(False)
            previous = auth['token']
            with page.expect_response('**/terminal/pair') as response:
                page.tap('#retry')
            auth = response.value.json()
            authorized = time.monotonic()
            assert auth['remembered'] and auth['token'] != previous
            post('/terminal/list', token=previous, expected=401)
            page.tap(pane)
            resumed('One-tap renewal without a QR or page reload')
        if locked.exists():
            locked.unlink()
            assert worker.wait(timeout=12) != 0
            worker = start(b'Waiting for phone')
            resumed('Unlock after final renewal')
        page.goto('about:blank')

    cli('disable')
    worker.wait(timeout=10)
    terminals.wait(timeout=10)
    print('Revoking delegated route access also closed terminal sharing', flush=True)

    # An independently authorized lock keyboard retains only its own grant.
    # Never submit any keys here, even to the synthetic locked desktop.
    cli('enable', 'office', '--allow-input', '--lock-keyboard', identity)
    worker = start(b'Waiting for phone')
    terminals = spawn(*args)
    wait_for('terminal access with desktop keyboard', back, worker, terminals)
    token = authenticate(entry)
    locked.touch()
    assert worker.wait(timeout=12) != 0
    worker = start(b'Locked')
    with page.expect_response(origin + '/pair') as response:
        page.goto(bookmark)
    keyboard = response.value.json()
    assert 'token' not in keyboard and 'lock_keyboard' in keyboard
    assert 'terminal_available' not in keyboard
    page.wait_for_selector('#lock-input')
    post('/terminal/list', token=keyboard['lock_keyboard'], expected=401)
    post('/frame', token=token, expected=403)
    assert post('/terminal/list', token=token)['machines'][0]['id'] == 'office'
    stop(terminals)
    assert api.get(entry).status == 404 and api.get(bookmark).status == 200
    assert locked.exists() and page.is_hidden('#remote')
    denied = work / 'while-locked.json'
    fresh = args[:-1] + ['--pair-file', denied]
    fresh[fresh.index('office')] = 'unapproved'
    assert spawn(*fresh).wait(timeout=8) != 0 and not denied.exists()
    assert spawn(*args).wait(timeout=8) != 0
    assert api.get(entry).status == 404 and locked.exists()
    page.goto('about:blank')
    locked.unlink()
    assert worker.wait(timeout=12) != 0
    cli('disable')
    print('An independent lock-keyboard grant survived stopping terminal access', flush=True)

    cli('enable', 'office')
    worker = start(b'Waiting for phone')
    desktop(200, control=False)
    leave_desktop()
    # A different profile is not covered by the browser's earlier grant.
    # Choosing the temporary PIN must never activate the lock-screen route.
    ticket = work / 'temporary.json'
    temporary = args[:-1] + ['--pair-file', ticket]
    temporary[temporary.index('office')] = 'temporary'
    terminals = spawn(*temporary)
    wait_for('private temporary invitation', ticket.exists, terminals, worker)
    pin = json.loads(ticket.read_text())['pin']
    ticket.unlink()
    wait_for('temporary terminal service', lambda: api.get(entry).status == 200, terminals)
    temporary_auth = (slow_monitor(work, terminals, pin, post) if slow_lock else
                      post('/terminal/pair', {'pin': pin}))
    assert not temporary_auth['remembered']
    locked.touch()
    assert terminals.wait(timeout=10) != 0
    assert worker.wait(timeout=10) != 0
    worker = start(b'Waiting for unlocked JWM desktop')
    assert not back() and locked.exists()
    stop(worker)
    locked.unlink()
    print('A temporary PIN session never survives locking', flush=True)

    # A new owner may reopen exactly the same profile. A missing desktop
    # pairing, changed route or missing certificate must stop even an idle
    # terminal worker with no desktop process to notify it of the change.
    folder, = (work / 'config/jwm/remote/phones').iterdir()
    tls, = folder.glob('tls-*.json')
    for path in (folder / 'paired.json', folder / 'route.json', tls):
        worker = start(b'Waiting for phone')
        terminals = spawn(*args)
        wait_for('remembered endpoint', back, worker, terminals)
        authenticate(entry)
        stop(worker)
        original = path.with_suffix('.original')
        path.rename(original)
        try:
            if path.name == 'route.json':
                route = json.loads(original.read_text())
                route['host'] = '127.0.0.2'
                path.write_text(json.dumps(route))
                path.chmod(0o600)
            assert terminals.wait(timeout=5) != 0
        finally:
            original.replace(path)
    cli('disable')
    print('Pairing, public origin and certificate changes stopped the dormant worker', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay-binary', type=Path, help='Use a separate, unmodified relay')
    parser.add_argument('--cold-starts', type=int, default=0, metavar='N',
                        help='Check N cold starts instead of the full suite unless combined with other checks')
    parser.add_argument('--compare-gzip', action='store_true',
                        help='Repeat each --cold-starts trial with plain and gzip assets')
    parser.add_argument('--pin-test-certificate', action='store_true',
                        help='Trust the temporary relay certificate for this run only (needs openssl)')
    parser.add_argument('--slow-lock', action='store_true',
                        help='Check independent 350ms WM queries on a fast loopback network')
    parser.add_argument('--cycles', type=int, default=0,
                        help='Exercise interruptions with one continuous browser tab')
    parser.add_argument('--suspend', type=int, choices=range(20, 61), metavar='SECONDS', default=0,
                        help='Simulate 20–60 seconds offline, with and without the lock')
    parser.add_argument('--expiry', choices=('idle', 'lifetime'),
                        help='Also wait for the real session time limit, then resume')
    parser.add_argument('--renewals', type=int, default=1, metavar='N',
                        help='Repeat --expiry N times with unique input and network/lock changes')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    if args.renewals < 1 or (args.renewals > 1 and not args.expiry):
        parser.error('use --expiry idle or --expiry lifetime for repeated renewals')
    if args.compare_gzip and not args.cold_starts:
        parser.error('--compare-gzip needs --cold-starts N')
    if args.cold_starts < 0 or args.cycles < 0:
        parser.error('test counts must be non-negative')
    relay_binary = (args.relay_binary or args.binary).resolve()

    def test(**fixture):
        if args.cold_starts:
            cold_starts(args.cold_starts, compare=args.compare_gzip, **fixture)
        if not args.cold_starts or args.cycles or args.suspend or args.expiry or args.slow_lock:
            shared(cycles=args.cycles, suspend=args.suspend, expiry=args.expiry,
                   slow_lock=args.slow_lock, relay_binary=relay_binary,
                   renewals=args.renewals, **fixture)

    with tempfile.TemporaryDirectory() as temp:
        LOCK['run'](args.binary.resolve(), Path(temp), None, terminal_test=test,
                    relay_binary=relay_binary, pin_test_certificate=args.pin_test_certificate)
