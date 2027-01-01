#!/usr/bin/env python3
"""Verify cancellation on a private relay with two paired desktops and a terminal.

A synthetic Frost adapter holds one frame while the next mobile input waits for
admission. Stop either service or revoke access through the CLI during the wait.
The adapter records text without executing it. No user service is contacted.
Use --stream-trials to exercise repeated opens and input alongside zero, one
or two live desktop streams instead of the cancellation checks. Add --menu-first
to start both desktop streams while the terminal catalog is open.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from functools import partial
import http.client
from itertools import count
import json
from pathlib import Path
from random import Random
import runpy
import socket
from statistics import median
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit


AUTO = runpy.run_path(str(Path(__file__).with_name('test-remote-terminal-access.py')))
SHARED = AUTO['FIXTURE']
wait_for = SHARED['wait_for']
stop = SHARED['stop']


def still_streaming(env, pages, action):
    """Both browsers must receive changed pixels across the terminal operation."""
    from Xlib import X, display

    sample = """() => {
        const source = document.querySelector('#video:not([hidden])') ||
                document.querySelector('#screen');
        const width = source.naturalWidth || source.width;
        const height = source.naturalHeight || source.height;
        if (!width || !height) return [];
        const ctx = document.createElement('canvas').getContext('2d');
        try {
            // The desktop pointer starts at the exact center of Xvfb.
            ctx.drawImage(source, width * .53, height * .53, 1, 1, 0, 0, 1, 1);
            return [...ctx.getImageData(0, 0, 1, 1).data];
        } catch { return []; }
    }"""
    connection = display.Display(env['DISPLAY'])
    screen = connection.screen()
    marker = screen.root.create_window(
        screen.width_in_pixels // 2 - 80, screen.height_in_pixels // 2 - 80,
        160, 160, 0, X.CopyFromParent, X.InputOutput, X.CopyFromParent,
        override_redirect=True, background_pixel=0xd02020)
    marker.map()
    connection.sync()

    def observe(channel):
        for page in pages:
            def seen():
                color = page.evaluate(sample)
                return color and color[channel] > 145 and color[1 - channel] < 95
            wait_for('new private desktop color', seen)
            assert page.is_visible('body[data-state="connected"] #remote')

    try:
        observe(0)
        result = action()
        marker.change_attributes(background_pixel=0x20d020)
        marker.clear_area()
        connection.sync()
        observe(1)
        return result
    finally:
        marker.destroy()
        connection.close()


def menu_with_desktops(env, clients, mobile, origin):
    """Two active video clients must be able to reuse their feedback channels
    even when the phone opened the terminal catalog before either video.
    """
    reused = [0, 0]
    observers = []

    def observe(index, event):
        response = event['response']
        if (response['url'] == origin + '/feedback' and response['status'] == 204
                and response['connectionReused']):
            reused[index] += 1

    def idle():
        for _ in range(2):
            reply = mobile.wait_for_event(
                'response', predicate=lambda rep: rep.url == origin + '/terminal/list', timeout=14000)
            assert reply.status in (200, 204)
            assert mobile.is_visible('.session') and mobile.is_hidden('#text')
        assert min(reused) >= 2, reused

    try:
        for index, browser in enumerate(clients):
            cdp = browser.context.new_cdp_session(browser)
            observers.append(cdp)
            cdp.send('Network.enable')
            cdp.on('Network.responseReceived', partial(observe, index))
        still_streaming(env, clients, idle)
    finally:
        for cdp in observers:
            cdp.detach()
    mobile.goto('about:blank')
    print(f'Both desktops reused feedback connections during menu refresh ({reused})', flush=True)


def measure_streams(env, clients, mobile, origin, entry, writes, trials, desktops):
    """Keep the same input timings across runs, without assuming a particular CPU."""
    viewers = clients[:desktops]
    for browser in clients[desktops:]:
        with browser.expect_response(origin + '/disconnect'):
            browser.click('#disconnect')
        browser.goto('about:blank')
    expected, openings, deliveries = [], [], []
    rng = Random(107)
    requests = 0

    def observe(req):
        nonlocal requests
        if req.url == origin + '/terminal/input':
            requests += 1

    mobile.on('request', observe)

    def open_and_write():
        begin = time.monotonic()
        # This wait includes navigation and all assets. A cold browser can
        # queue behind idle speculative TLS connections on a busy relay.
        with mobile.expect_response('**/terminal/pair', timeout=32000) as response:
            page = mobile.goto(entry, timeout=32000)
        assert page.status == 200 and response.value.json()['remembered']
        mobile.wait_for_selector('.session')
        if mobile.is_visible('#dismiss'):
            mobile.tap('#dismiss')
        mobile.tap('.session')
        mobile.wait_for_selector('#live[data-state=ok]')
        mobile.wait_for_selector('#arm:enabled')
        openings.append(time.monotonic() - begin)
        mobile.tap('#arm:enabled')
        mobile.tap('#sheet-body button.primary')
        mobile.wait_for_selector('#text')
        if mobile.get_attribute('#submit-mode', 'aria-pressed') == 'true':
            mobile.tap('#submit-mode')
        gaps = rng.sample((0, 35, 85, 110, 170, 215, 275, 315, 375, 465, 595, 730, 845, 920), 7)
        for delay in (0, *gaps):
            marker = f'fixture-{len(expected) + 1}'
            mobile.wait_for_selector('#text:enabled')
            mobile.wait_for_timeout(delay)
            mobile.fill('#text', marker)
            begin = time.monotonic()
            with mobile.expect_response('**/terminal/input') as sent:
                mobile.tap('#send:enabled')
            deliveries.append((time.monotonic() - begin) * 1000)
            assert sent.value.status == 200 and sent.value.json()['status'] == 'accepted'
            expected.append(('frost', dict(kind='text', text=marker, submit=False)))
            assert writes == expected and requests == len(expected)
        mobile.goto('about:blank')

    for trial in range(trials):
        still_streaming(env, viewers, open_and_write)
        print(f'Trial {trial + 1}/{trials}, first frame {openings[-1]:.2f}s, '
              f'input median {median(deliveries[-8:]):.0f}ms', flush=True)
    assert writes == expected and requests == len(expected) == 8 * trials
    print(f'{desktops} desktop streams, {requests} individual writes, '
          f'first frame median {median(openings):.2f}s, input median {median(deliveries):.1f}ms, '
          f'maximum {max(deliveries):.0f}ms', flush=True)


def exercise(*, binary, work, env, cleanup, bookmark, wm, page, phone, spawn, cli, scan,
             start, identity, relay, addr, key, relogin, stream_trials, desktops, menu_first=False, **kwargs):
    origin = bookmark.removesuffix('/connect')
    entry = origin + '/terminal/connect'
    connect = SHARED['private_connection'](work, origin)
    peer, mobile = phone(), phone()
    pool = cleanup.enter_context(ThreadPoolExecutor(max_workers=2))
    stall, entered, release, timed_out = (threading.Event() for _ in range(4))
    writes, expected = [], []
    views, sequences = count(1), count(1)
    access = [binary, 'terminal', 'access']
    profile = ['--name', 'office', '--apps', 'frost', '--allow-input', '--allow-locked']
    AUTO['install_test_manager'](work)

    def on_read():
        if stall.is_set():
            stall.clear()
            entered.set()
            if not release.wait(1.25):
                timed_out.set()

    def attach():
        path = work / 'jterm-remote-v1/frost.sock'
        wait_for('private adapter', path.is_socket, terminals)
        stream = cleanup.enter_context(socket.socket(socket.AF_UNIX))
        stream.connect(str(path))
        threading.Thread(target=SHARED['adapter'], daemon=True,
                         args=(stream, 'frost', writes, {'frost': 0}, on_read)).start()

    def request(path, token, body=None, sent=None):
        conn = connect()
        try:
            data = json.dumps(body).encode() if body is not None else None
            headers = {'Origin': origin, 'Authorization': 'Bearer ' + token,
                       'Content-Type': 'application/json', 'Connection': 'close'}
            conn.request('POST', '/terminal/' + path, data, headers)
            if sent is not None:
                sent.set()
            reply = conn.getresponse()
            data = reply.read()
            return reply.status, json.loads(data) if reply.status == 200 else None
        finally:
            conn.close()

    def ok(path, body=None):
        status, data = request(path, token, body)
        assert status == 200, (path, status)
        return data

    def pair_terminal(url, automatic=False):
        with mobile.expect_response('**/terminal/pair') as response:
            mobile.goto(url)
        auth = response.value.json()
        assert auth['remembered'] and auth['control']
        assert auth.get('automatic', False) == automatic
        if menu_first:
            mobile.wait_for_selector('.session')
            if mobile.is_visible('#dismiss'):
                mobile.tap('#dismiss')
        else:
            mobile.goto('about:blank')
        return auth['token']

    def pair_desktop(browser, url, available=True):
        with browser.expect_response(origin + '/pair') as response:
            browser.goto(url)
        browser.wait_for_selector('body[data-state="connected"] #remote')
        auth = response.value.json()
        assert auth['remembered'] and auth.get('terminal_available', False) == available
        return auth

    def launch_terminal():
        worker_env = dict(env)
        worker_env.pop('NOTIFY_SOCKET', None)
        process = subprocess.Popen([*access, 'run'], env=worker_env, cwd=work,
                                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        cleanup.callback(stop, process)
        return process

    def service(*args):
        nonlocal terminals
        # The private systemctl shim only records the start request. Run
        # the worker ourselves, independently of the desktop's READY socket.
        if args:
            marker = work / 'start-terminals'
            marker.unlink(missing_ok=True)
            controller = spawn(*access, *args)
            wait_for('start request', marker.exists, controller, worker)
        terminals = launch_terminal()
        if args:
            assert controller.wait(timeout=10) == 0
        attach()
        wait_for('terminal route', lambda: mobile.request.get(entry).status == 200, terminals)
        return pair_terminal(entry, automatic=True)

    def packet(target, label):
        return dict(**target, seq=next(sequences),
                    input=dict(kind='text', text=label, submit=False))

    def current():
        panes = wait_for('private Frost', lambda: ok('list')['machines'][0]['panes'],
                         worker, terminals)
        pane, = panes
        assert pane['app'] == 'frost'
        view = dict(machine='office', pane=pane['id'], view=next(views))
        frame = ok('frame', view)['frame']
        target = dict(**view, generation=frame['generation'])
        return view, target

    def live(label):
        view, target = current()
        first = packet(target, label)
        assert ok('input', first)['status'] == 'accepted'
        assert request('input', token, first)[0] == 409
        expected.append(('frost', first['input']))
        assert writes == expected
        return view, target

    def stopped(future):
        try:
            return future.result(timeout=10)[0]
        except (ConnectionError, http.client.IncompleteRead):
            return None

    def cancel(label, action):
        view, target = live(label)
        pending = packet(target, 'queued-' + label)
        sent = threading.Event()
        release.clear()
        entered.clear()
        stall.set()
        frame = pool.submit(request, 'frame', token, view)
        try:
            assert entered.wait(4)
            queued = pool.submit(request, 'input', token, pending, sent)
            assert sent.wait(0.5)
            time.sleep(0.06)
            assert not queued.done() and not frame.done()
            action()
            time.sleep(0.1)
        finally:
            release.set()
        decision = stopped(queued)
        stopped(frame)
        assert decision in (None, 401, 404, 409, 503), (label, decision)
        assert writes == expected and not timed_out.is_set()
        print(f'{label} canceled waiting input without replay', flush=True)
        return pending

    def login(offline):
        nonlocal wm, relay, terminals, worker, token
        prior = packet(current()[1], 'previous login')
        stop(wm)
        assert worker.wait(timeout=12) != 0
        ipc = work / 'jwm-ipc.sock'
        ipc.unlink(missing_ok=True)
        for browser in (page, peer):
            browser.goto('about:blank')
        host = urlsplit(origin)

        def closed():
            with socket.socket() as test:
                test.settimeout(0.5)
                return test.connect_ex((host.hostname, host.port)) != 0

        wait_for('no phone listener after logout', closed, relay)
        if offline:
            # Keep the already-approved terminal worker through logout,
            # before the desktop and network are available again.
            stop(relay)
        else:
            # Reverse the order. The desktop starts before the terminal.
            stop(terminals)
        worker = start(b'Waiting for unlocked JWM desktop')
        time.sleep(0.3)
        assert closed() and worker.poll() is None
        wm = spawn(*wm.args)
        wait_for('fresh test WM', ipc.is_socket, wm)
        if offline:
            assert worker.wait(timeout=10) != 0
            time.sleep(5)
            worker = spawn(binary, 'phone-access', 'serve')
            assert worker.wait(timeout=10) != 0 and terminals.poll() is None
            relay = spawn(relay.args[0], 'relay', '--listen', addr, '--relay-key-file', key,
                          '--phone-id', 'office', '--phone-listen', host.netloc)
            time.sleep(5)
            worker = start(b'Waiting for phone')
            assert request('input', token, prior)[0] == 409
            token = pair_terminal(entry, automatic=True)
        else:
            def ready():
                try:
                    return mobile.request.get(bookmark, timeout=1000).status == 200
                except Exception:
                    return False
            wait_for('desktop after login', ready, worker, wm)
        assert pair_desktop(page, bookmark, offline)['browser_id'] == identity
        assert pair_desktop(peer, bookmark, offline)['browser_id'] == added

        def duplicates():
            assert launch_terminal().wait(timeout=8) != 0
            assert spawn(binary, 'phone-access', 'serve').wait(timeout=8) != 0
            return token

        previous = token
        token = still_streaming(env, (page, peer), duplicates if offline else service)
        if not offline:
            assert request('input', previous, prior)[0] == 401
        current()
        assert writes == expected
        mode = 'offline, terminal first' if offline else 'online, desktop first'
        print(f'Relogin ({mode}) preserved both streams and refused prior input', flush=True)

    cli('enable', 'office', '--allow-input')
    worker = start(b'Waiting for phone')
    terminals = spawn(binary, 'terminal', 'serve', '--via-phone', '--remember', '--gui', *profile)
    url = wait_for('terminal QR', lambda: scan('JTerm Remote'), terminals, worker)
    attach()
    token = pair_terminal(url)
    first = pair_desktop(page, bookmark)
    assert first['browser_id'] == identity
    cli('add-browser', 'office')
    invite = wait_for('second desktop QR', lambda: scan('Add browser'), wm, worker)
    second = pair_desktop(peer, invite)
    added = second['browser_id']
    assert added != identity and added in cli('browsers', 'office')
    page.wait_for_selector('body[data-state="connected"] #remote')
    for grant in (first, second):
        assert request('list', grant['token'])[0] == 401
    print('Two active desktop browsers and an independent terminal paired', flush=True)
    if stream_trials:
        if menu_first:
            menu_with_desktops(env, (page, peer), mobile, origin)
        measure_streams(env, (page, peer), mobile, origin, entry, writes, stream_trials, desktops)
        cli('disable')
        terminals.wait(timeout=10)
        worker.wait(timeout=10)
        return

    pending = cancel('desktop stop', worker.terminate)
    worker.wait(timeout=10)
    worker = start(b'Waiting for phone')
    assert request('input', token, pending)[0] == 409
    assert pair_desktop(page, bookmark)['browser_id'] == identity
    assert pair_desktop(peer, bookmark)['browser_id'] == added

    pending = cancel('terminal stop', terminals.terminate)
    terminals.wait(timeout=10)
    assert request('input', token, pending)[0] == 404
    previous, token = token, service('enable', *profile)
    assert request('input', previous, pending)[0] == 401
    assert writes == expected

    def revoke(action):
        assert spawn(*access, action).wait(timeout=8) == 0

    pending = cancel('terminal access disable', lambda: revoke('disable'))
    terminals.wait(timeout=10)
    assert request('input', token, pending)[0] == 404
    previous, token = token, service('resume')
    assert request('input', previous, pending)[0] == 401
    if relogin:
        login(offline=True)
        login(offline=False)

    cli('revoke-browser', 'office', added)
    peer.wait_for_selector('body[data-state="ended"] #connect:enabled')
    assert added not in cli('browsers', 'office') and identity in cli('browsers', 'office')
    assert page.is_visible('body[data-state="connected"] #remote')
    print('Revoking one browser preserved the other desktop and terminal', flush=True)
    pending = cancel('phone access disable', lambda: cli('disable'))
    terminals.wait(timeout=10)
    worker.wait(timeout=10)

    # Re-enabling the same route can restore the pairing but never the old
    # request. Forgetting the terminal must leave desktop access intact.
    cli('enable', 'office', '--allow-input')
    worker = start(b'Waiting for phone')
    previous, token = token, service()
    assert request('input', previous, pending)[0] == 401
    assert pair_desktop(page, bookmark)['browser_id'] == identity
    pending = cancel('terminal access forget', lambda: revoke('forget'))
    terminals.wait(timeout=10)
    assert request('input', token, pending)[0] == 404
    assert page.is_visible('body[data-state="connected"] #remote')
    assert writes == expected and len(writes) == 5
    cli('disable')
    worker.wait(timeout=10)
    print('Only the five confirmed writes reached the adapter', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--pin-test-certificate', action='store_true',
                        help='trust only the temporary test relay certificate (needs openssl)')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--relogin', action='store_true',
                      help='also restart the private WM and simulate offline service retries')
    mode.add_argument('--stream-trials', type=int, default=0, metavar='N',
                      help='measure N fresh terminal opens with eight distinct writes each')
    parser.add_argument('--desktops', type=int, choices=(0, 1, 2),
                        help='active desktop browsers during --stream-trials (default 2)')
    parser.add_argument('--menu-first', action='store_true',
                        help='keep the terminal catalog open while both video clients connect')
    args = parser.parse_args()
    if not __debug__:
        parser.error('test assertions require Python without -O')
    if args.stream_trials < 0 or (args.desktops is not None and not args.stream_trials):
        parser.error('use --stream-trials N with a positive count for desktop comparisons')
    if args.menu_first and (not args.stream_trials or args.desktops in (0, 1)):
        parser.error('--menu-first requires --stream-trials N with two desktop browsers')
    test = partial(exercise, menu_first=args.menu_first, relogin=args.relogin,
                   stream_trials=args.stream_trials, desktops=2 if args.desktops is None else args.desktops)
    with tempfile.TemporaryDirectory() as temp:
        SHARED['LOCK']['run'](args.binary.resolve(), Path(temp), None, terminal_test=test,
                              relay_binary=(args.relay_binary or args.binary).resolve(),
                              pin_test_certificate=args.pin_test_certificate)
