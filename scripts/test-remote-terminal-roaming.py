#!/usr/bin/env python3
"""Switch a paired mobile Chromium session between two isolated network paths.

Requires Linux with unprivileged user/network namespaces, Python 3.12+, iproute2
(ip and tc with netem), util-linux, OpenSSL, Playwright Chromium and the Xvfb dependencies
of jterm_core's native-terminal-remote-smoke.py. Supply the same flat --bin-dir.
No default routes, user desktop, systemd services or public relay are involved.
"""
import argparse
import base64
from collections import Counter
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent


class Paths:
    """Add a second phone subnet to the private jterm_core relay fixture."""

    def __init__(self, lab, original_net):
        assert lab.net and os.readlink('/proc/self/ns/net') != original_net
        self.relay = lab.net[lab.env['relay']['XDG_RUNTIME_DIR']]
        self.host = lab.https.split(':')[0]
        self.second = False
        assert self.relay[:2] == ['nsenter', '-t']
        assert not self.run('ip', 'route', 'show', 'default')
        assert not self.run(*self.relay, 'ip', 'route', 'show', 'default')
        first = self.route(self.host)
        peer = self.route(first['prefsrc'], *self.relay)
        self.phones = (first['dev'], 'mobile2')
        self.peers = (peer['dev'], 'uplink2')
        self.sources = (first['prefsrc'], '198.51.100.2')
        self.run('ip', 'link', 'add', 'mobile2', 'type', 'veth', 'peer', 'name', 'uplink2')
        self.run('ip', 'link', 'set', 'uplink2', 'netns', self.relay[2])
        self.run(*self.relay, 'ip', 'addr', 'add', '198.51.100.1/30', 'dev', 'uplink2')
        self.run(*self.relay, 'ip', 'link', 'set', 'uplink2', 'up')
        self.delay(35)

    @staticmethod
    def run(*args):
        return subprocess.check_output(args, text=True, timeout=5)

    def route(self, address, *prefix):
        return json.loads(self.run(*prefix, 'ip', '-j', '-4', 'route', 'get', address))[0]

    def delay(self, ms):
        self.run(*self.relay, 'tc', 'qdisc', 'replace', 'dev', self.peers[self.second],
                 'root', 'netem', 'delay', f'{ms}ms')

    def switch(self, page, overlap):
        # The browser either sees an actual outage or gets a working new route
        # before the old one drops. In the latter case no online event is due.
        old = self.phones[self.second]
        previous = self.sources[self.second]

        def drop():
            self.run('ip', 'link', 'set', old, 'down')
            self.run('ip', 'addr', 'del', previous + '/30', 'dev', old)

        if not overlap:
            drop()
            page.wait_for_timeout(800)
            page.wait_for_selector('#live[data-state=bad]')
        self.second = not self.second
        self.delay(90 if self.second else 35)
        self.run('ip', 'addr', 'add', self.sources[self.second] + '/30', 'dev', self.phones[self.second])
        self.run('ip', 'link', 'set', self.phones[self.second], 'up')
        if self.second:
            self.run('ip', 'route', 'replace', self.host + '/32', 'via', '198.51.100.1', 'dev', 'mobile2')
        elif self.run('ip', 'route', 'show', 'exact', self.host + '/32'):
            self.run('ip', 'route', 'del', self.host + '/32')
        if overlap:
            page.wait_for_timeout(40)
            drop()
        path = self.route(self.host)
        assert path['dev'] == self.phones[self.second] and path['prefsrc'] == self.sources[self.second]
        assert not self.run('ip', 'route', 'show', 'default')


def exercise(lab, paths, fixtures, entry, page, rounds, data_saver):
    from playwright.sync_api import Error, expect

    sent, received = Counter(), Counter()
    errors = []

    def request(req):
        address = urlsplit(req.url)
        if address.netloc != lab.https:
            errors.append('unexpected destination')
        sent[address.path] += 1

    def reply(response):
        if response.ok:
            received[urlsplit(response.url).path] += 1

    page.set_default_timeout(16000)
    cdp = page.context.new_cdp_session(page)
    if data_saver:
        cdp.send('Emulation.setDataSaverOverride', {'dataSaverEnabled': True})
    page.on('request', request)
    page.on('response', reply)
    page.on('pageerror', lambda error: errors.append(type(error).__name__))
    assert urlsplit(entry).hostname == paths.host and entry.startswith('https://') and '#pair=' in entry
    bookmark = entry.split('#')[0]
    try:
        page.goto(entry)
    except Error:
        raise RuntimeError('Private pairing page failed to load') from None
    del entry
    expect(page.locator('.session')).to_have_count(len(fixtures))
    assert page.url == bookmark
    page.tap('#dismiss')
    expected = {app: b'' for app in fixtures}
    writes = 0

    def until(check, label):
        deadline = time.monotonic() + 16
        while not check():
            if time.monotonic() >= deadline:
                raise TimeoutError(label)
            page.wait_for_timeout(75)

    def verify():
        assert not errors, errors
        assert sent['/challenge'] == sent['/pair'] == 1
        assert sent['/input'] == writes
        for app, receipt in fixtures.items():
            assert receipt.read_bytes() == expected[app], f'unexpected PTY input in {app}'

    def open_pane(app):
        page.locator('.session').filter(has_text=app.title()).tap()
        page.wait_for_selector('#arm:enabled')
        assert page.is_hidden('#controls') and not page.input_value('#text')
        expect(page.locator('#rows')).to_contain_text('READY-0-')

    def arm():
        page.tap('#arm:enabled')
        page.tap('#sheet .primary')
        page.wait_for_selector('#text')

    def back():
        if page.is_visible('#controls'):
            page.tap('#lock')
        page.tap('#quick-list')
        page.wait_for_selector('#terminal', state='hidden')
        assert not page.text_content('#rows')
        verify()

    def send(app, text, delay_ack=False):
        nonlocal writes
        page.fill('#text', text)
        page.tap('#send:enabled')
        writes += 1
        expected[app] += (text + '\r').encode()
        # The PTY is independent of the browser and the response path.
        until(lambda: fixtures[app].read_bytes() == expected[app], f'{app} receipt')
        if not delay_ack:
            page.wait_for_selector('#send:enabled')
            verify()

    def switch(state, overlap=False):
        paths.switch(page, overlap)
        started = time.monotonic()
        path = '/frame' if state == 'ok' else '/list'
        before = received[path]
        until(lambda: received[path] > before, f'successful {path} on new route')
        page.wait_for_selector(f'#live[data-state={state}]')
        assert page.url == bookmark
        assert page.is_hidden('#controls') and not page.input_value('#text')
        verify()
        return round((time.monotonic() - started) * 1000)

    def read_history(app, overlap, search):
        page.tap('#history:enabled')
        page.wait_for_selector('#terminal.reviewing')
        until(lambda: page.locator('#rows > div').count() > 96 and page.is_enabled('#older'), 'first page')
        frozen = page.text_content('#rows')
        numbers = re.findall(r'P(\d{6})', frozen)
        assert len(numbers) > 80 and 'HIDDEN_SECRET' not in frozen
        assert list(map(int, numbers)) == list(range(int(numbers[0]), int(numbers[-1]) + 1))
        if search:
            sample = numbers[len(numbers) // 2]
            page.tap('#find')
            page.fill('#find-query', sample)
            expect(page.locator('#rows mark')).to_have_text(sample)
            page.tap('#copy-lines')
            assert sample in page.input_value('#copy-text')
            page.tap('#close')
        position = page.locator('#screen').evaluate('el => el.scrollTop')
        elapsed = switch('paused', overlap)
        assert page.text_content('#rows') == frozen
        assert abs(page.locator('#screen').evaluate('el => el.scrollTop') - position) <= 1
        if search:
            expect(page.locator('#rows mark')).to_have_text(sample)
            page.tap('#find-close')
        before = received['/history']
        page.locator('#screen').evaluate('el => el.scrollTop = 0')
        until(lambda: received['/history'] > before and page.text_content('#rows') != frozen, 'older page')
        page.tap('#bottom')
        page.wait_for_selector('#arm:enabled')
        assert page.is_hidden('#controls')
        kind = 'overlap' if overlap else 'gap'
        print(f'ok  {app} {kind} history, new catalog in {elapsed} ms', flush=True)

    def idle(label):
        # Use real time so the relay's keep-alive and the gateway's idle
        # timers see the same intervals as the browser.
        assert page.evaluate('navigator.connection.saveData === true')
        page.wait_for_timeout(30000)
        before = sent.copy()
        page.wait_for_timeout(11500)
        requests = sent - before
        assert 3 <= requests['/frame'] <= 6 and 1 <= requests['/list'] <= 3, requests
        assert not requests['/input'] and not requests['/pair']
        verify()
        print(f'ok  saver idle {label}, {dict(requests)}', flush=True)

    for n in range(rounds):
        open_pane('frost')
        if data_saver:
            idle('before handoff')
            elapsed = switch('ok')
            print(f'ok  saver handoff, first frame in {elapsed} ms', flush=True)
        arm()
        page.fill('#text', '未发送')
        page.tap('#edit-draft')
        page.fill('#draft-text', '未确认的草稿')
        switch('ok')
        assert not page.locator('#draft-text').count()
        back()
        for index, app in enumerate(fixtures):
            open_pane(app)
            if data_saver and index < 2:
                idle(f'{app} before history')
            read_history(app, (n + index) % 2 == 0, (n + index) % 3 != 1)
            arm()
            send(app, f'{app} 第{n+1}轮')
            back()
        # Lose a response only after the actual PTY has received the input.
        # A fresh healthy screen must not turn it into a second submission.
        app = list(fixtures)[n % len(fixtures)]
        open_pane(app)
        arm()
        paths.delay(900)
        confirmed = received['/input']
        send(app, f'延迟回执 {n+1}', delay_ack=True)
        switch('ok')
        until(lambda: page.get_attribute('#controls', 'aria-busy') == 'false', 'pending receipt')
        assert received['/input'] == confirmed, 'test did not interrupt the delayed response'
        expect(page.locator('#warning')).to_contain_text(re.compile('可能已执行|尚未确认|切勿重复'))
        page.wait_for_selector('#live[data-state=ok]')
        back()
        cdp.send('HeapProfiler.collectGarbage')
        heap = cdp.send('Runtime.getHeapUsage')['usedSize'] / 2**20
        print(f'ok  round {n+1}, {writes} distinct inputs, heap {heap:.2f} MiB', flush=True)
    page.tap('#exit')
    page.tap('#sheet button.danger')
    page.wait_for_selector('#retry')
    expect(page.locator('#intro')).to_contain_text('已断开连接')
    verify()
    switches = rounds * (len(fixtures) + 2 + int(data_saver))
    print(f'PASS one pairing, {switches} handoffs, {writes} exact PTY writes')


def test_certificate(lab, fingerprint):
    # Trust just this new private relay fixture, without changing the user or
    # system certificate store. A global HTTPS override also changes Chrome's
    # handshake and connection reuse during handoff.
    cert, = (Path(lab.env['studio']['XDG_CONFIG_HOME']) / 'jwm/remote/terminals/phones').glob('*/tls-*.json')
    der = bytes(json.loads(cert.read_text())['certificate'])
    assert hashlib.sha256(der).hexdigest() == fingerprint
    pem = subprocess.check_output(['openssl', 'x509', '-inform', 'DER', '-pubkey', '-noout'], input=der)
    spki = subprocess.check_output(['openssl', 'pkey', '-pubin', '-outform', 'DER'], input=pem)
    return base64.b64encode(hashlib.sha256(spki).digest()).decode('ascii')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', required=True, type=Path)
    parser.add_argument('--core-dir', type=Path, default=HERE.parents[1] / 'jterm_core')
    parser.add_argument('--relay-binary', type=Path)
    parser.add_argument('--rounds', type=int, default=1)
    parser.add_argument('--data-saver', action='store_true',
                        help='Also exercise Chromium Data Saver after real idle intervals (+125 s per round)')
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error('Use Python assertions and at least one round')
    scripts = args.core_dir.resolve() / 'scripts'
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(scripts))
    native = runpy.run_path(str(scripts / 'native-terminal-remote-smoke.py'))
    if not os.environ.pop('JTERM_ROAMING_XVFB', ''):
        with tempfile.TemporaryDirectory(prefix='roaming-xvfb-') as root:
            env = native['private_env'](Path(root))
            env['JTERM_ROAMING_XVFB'] = '1'
            env['PLAYWRIGHT_BROWSERS_PATH'] = os.environ.get(
                'PLAYWRIGHT_BROWSERS_PATH', str(Path.home() / '.cache/ms-playwright'))
            if 'CHROMIUM_PATH' in os.environ:
                env['CHROMIUM_PATH'] = os.environ['CHROMIUM_PATH']
            return subprocess.call(['xvfb-run', '-a', '-s', '-screen 0 1650x1050x24 -nolisten tcp',
                                    sys.executable, '-Bu', *sys.argv], env=env)
    display = os.environ['DISPLAY'].split(':')[-1].split('.')[0]
    if not display.isdigit() or not int(display):
        parser.error('This test requires an isolated Xvfb display')
    server = Path(f'/tmp/.X{display}-lock').read_text().strip()
    if Path(f'/proc/{server}/exe').resolve().name != 'Xvfb':
        parser.error('This test requires Xvfb')
    options = SimpleNamespace(backend='x11', mode='raw', tabs=False, netns=True,
                              bin_dir=args.bin_dir.resolve(), fixture_script=HERE / 'test-remote-terminal-pty.py',
                              relay_binary=args.relay_binary.resolve() if args.relay_binary else None)
    original_net = os.readlink('/proc/self/ns/net')
    with tempfile.TemporaryDirectory(prefix='jtr-', dir='/tmp') as tmp, ExitStack() as cleanup:
        lab = native['Harness'](Path(tmp), options, cleanup)
        paths = Paths(lab, original_net)
        lab.start_relay()
        fixtures = {}
        for machine, apps in native['HOSTS'].items():
            lab.host(machine)
            for app in apps:
                lab.launch(machine, app)
                fixtures[app] = lab.path / machine / app / 'received'
        assert set(fixtures) == set(native['APPS'])
        for app, receipt in fixtures.items():
            native['eventually'](receipt.exists, app + ' fixture', timeout=45)
        _, path = lab.serve('roam', remember=True)
        invitation = json.loads(path.read_text())
        path.unlink()
        pin = test_certificate(lab, invitation['fingerprint'])
        from playwright.sync_api import sync_playwright
        with sync_playwright() as pw:
            browser = pw.chromium.launch(env=native['private_env'](lab.path / 'browser'),
                                         args=['--ignore-certificate-errors-spki-list=' + pin],
                                         executable_path=os.environ.get('CHROMIUM_PATH'))
            try:
                page = browser.new_page(viewport=dict(width=393, height=852), is_mobile=True, has_touch=True,
                                        locale='zh-CN', service_workers='block')
                exercise(lab, paths, fixtures, invitation['url'], page, args.rounds, args.data_saver)
            finally:
                browser.close()


if __name__ == '__main__':
    os.umask(0o077)
    sys.exit(main())
