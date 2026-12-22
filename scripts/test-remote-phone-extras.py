#!/usr/bin/env python3
"""Exercise explicit phone permissions, X11 clipboard and both file directions.

Requires the same Xvfb/Chromium setup as test-remote-phone-pairing plus xclip.
Never use the logged-in user's desktop, Downloads or sound server.
"""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess
import tempfile

from playwright.sync_api import sync_playwright

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-phone.py')))
launch, stop, wait_for = (helpers[k] for k in ('launch', 'stop', 'wait_for'))


def run(args, work):
    with ExitStack() as cleanup:
        if args.test_wake:
            previous = os.readlink('/proc/self/ns/net')
            os.unshare(os.CLONE_NEWNET)
            assert os.readlink('/proc/self/ns/net') != previous
            for command in ('link set lo up', 'link add sender type veth peer name receiver',
                            'addr add 10.77.0.1/24 dev sender', 'link set receiver up', 'link set sender up'):
                subprocess.run(['ip', *command.split()], check=True)
            assert not subprocess.check_output(['ip', 'route', 'show', 'default'])
            packets = cleanup.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
            packets.bind(('0.0.0.0', 9))
            packets.settimeout(4)
        server, display = launch()
        cleanup.callback(stop, server)
        env = dict(DISPLAY=display, PATH=os.environ['PATH'], HOME=str(work), XDG_SESSION_TYPE='x11',
                   XDG_RUNTIME_DIR=str(work), XDG_STATE_HOME=str(work / 'state'), LANG='C.UTF-8',
                   XDG_CONFIG_HOME=str(work / 'config'), XDG_CACHE_HOME=str(work / 'cache'))
        if args.test_tone:
            assert os.environ.get('PULSE_SERVER') == 'unix:' + os.environ['XDG_RUNTIME_DIR'] + '/pulse/native'
            assert subprocess.check_output(['pactl', 'get-default-sink'], text=True).strip() == 'jwm-private'
            env['PULSE_SERVER'] = os.environ['PULSE_SERVER']

        def spawn(name, *argv, stdin=subprocess.DEVNULL):
            log = cleanup.enter_context((work / name).open('wb'))
            proc = subprocess.Popen(argv, env=env, stdin=stdin, stdout=log, stderr=log)
            cleanup.callback(stop, proc)
            return proc

        def announced(name, proc, pattern):
            return wait_for(name, lambda: re.search(pattern, (work / name).read_text()), proc, server)[1]

        key = work / 'relay.key'
        if args.test_wake:
            subprocess.run([args.binary, 'wake', 'add', 'office', '--mac', '02:aa:00:11:22:33',
                            '--source', '10.77.0.1'], check=True, env=env)
        subprocess.run([args.binary, 'keygen', '--output', key], env=env, capture_output=True, check=True)
        relay = spawn('relay', args.relay_binary or args.binary, 'relay', '--listen', '127.0.0.1:0',
                      '--relay-key-file', key, '--phone-id', 'extras', '--phone-listen', '127.0.0.1:0')
        endpoint = announced('relay', relay, r'relay listening on (127\.0\.0\.1:\d+)')
        host = spawn('host', args.binary, 'phone', '--allow-input', '--relay', 'extras@' + endpoint,
                     '--relay-key-file', key, '--allow-files', '--allow-clipboard',
                     *(['--allow-audio'] if args.test_tone else []),
                     *(['--allow-wake'] if args.test_wake else []))
        url = announced('host', host, r'(https://127\.0\.0\.1:\d+/)')
        pin = announced('host', host, r'PIN: (\d{8})')
        # Headless Chromium owns the phone-side clipboard. Do not inherit
        # either the user's display or the host fixture's X11 selection.
        browser = cleanup.enter_context(sync_playwright()).chromium.launch(
            executable_path=os.getenv('CHROMIUM_PATH'),
            env={k: v for k, v in env.items() if k not in ('DISPLAY', 'PULSE_SERVER')})
        cleanup.callback(browser.close)
        page = browser.new_page(ignore_https_errors=True, viewport={'width': 390, 'height': 820},
                                has_touch=True, is_mobile=True)
        page.set_default_timeout(10000)
        errors = []
        page.on('pageerror', lambda error: errors.append(str(error)))
        if args.test_tone:
            page.add_init_script("""
                window.tone = { samples: 0, crossings: 0, previous: 0 };
                const start = AudioBufferSourceNode.prototype.start;
                AudioBufferSourceNode.prototype.start = function(...args) {
                    for (const sample of this.buffer.getChannelData(0)) {
                        if (sample >= 0 && tone.previous < 0) tone.crossings++;
                        tone.previous = sample;
                        if (Math.abs(sample) > .005) tone.samples++;
                    }
                    return start.apply(this, args);
                };
            """)
        page.goto(url)
        page.fill('#pin', pin)
        with page.expect_response('**/pair') as grant:
            page.tap('#connect')
        token = grant.value.json()['token']
        page.wait_for_selector('body[data-state=connected]')
        def request(path, data, expected, key=token):
            headers = {'Origin': url[:-1], 'Authorization': 'Bearer ' + key, 'Content-Type': 'application/json'}
            result = page.request.post(url + path, data=data, headers=headers)
            assert result.status == expected, (path, result.status, expected)
            return result.json() if expected == 200 else None

        request('files', {'op': 'list'}, 401, 'untrusted')
        request('clipboard', {'op': 'read'}, 401, 'untrusted')
        request('files', {'op': 'begin', 'name': '../escape', 'size': 1}, 422)
        request('files', {'op': 'begin', 'name': 'big', 'size': 64 * 1024 ** 2 + 1}, 413)
        page.tap('#details')
        page.tap('#devices-tab')
        page.tap('#add-device summary')
        page.fill('#device-name', '办公室')
        page.fill('#device-url', 'https://test.invalid:8445/connect#pair=bad')
        page.tap('#save-device')
        assert page.locator('#device-list a').count() == 0
        page.fill('#device-url', 'https://test.invalid:8445/connect')
        page.tap('#save-device')
        assert page.get_attribute('#device-list a', 'href') == 'https://test.invalid:8445/connect'
        assert 'pair=' not in page.evaluate('JSON.stringify(localStorage)')
        page.tap('#device-list button')
        assert page.evaluate('localStorage.length') == 0
        if args.test_wake:
            request('wake', {'op': 'send', 'id': 'other'}, 422)
            request('wake', {'op': 'send', 'id': 'office', 'port': 1}, 400)
            page.tap('#wake-list')
            page.tap('#wake-targets button')
            page.get_by_text('的唤醒包已发出', exact=False).wait_for()
            payload, sender = packets.recvfrom(1024)
            assert sender[0] == '10.77.0.1'
            assert payload == b'\xff' * 6 + bytes.fromhex('02aa00112233') * 16
            request('wake', {'op': 'send', 'id': 'office'}, 429)
            print('Authorized private relay sent exactly one 102-byte magic packet in an isolated LAN.')
        else:
            request('wake', {'op': 'list'}, 403)
        page.tap('[aria-controls="session-panel"]')
        if args.test_tone:
            assert not page.is_checked('#sound')
            page.tap('#sound')
            page.get_by_text('正在播放系统输出', exact=False).wait_for()
            page.wait_for_timeout(1000)
            samples = page.evaluate('tone')
            assert samples['samples'] > 12000 and samples['crossings'] > 400, samples
            page.tap('#sound')
            page.wait_for_timeout(300)
            assert not page.is_checked('#sound') and samples['samples'] <= page.evaluate('tone.samples')
            stopped = page.evaluate('tone.samples')
            page.wait_for_timeout(300)
            assert stopped == page.evaluate('tone.samples')
            print('Private playback monitor → browser PCM verified and muted.', samples['samples'], 'nonzero samples')
        else:
            request('audio', None, 403)
            assert page.is_hidden('#sound')
        with page.expect_response('**/transfer.js'):
            page.tap('#transfer-tab')
        page.wait_for_selector('#clipboard-tools')
        text = '你好，JWM ☕\nA very short line.'
        page.fill('#clipboard-text', text)
        page.tap('#clipboard-send')
        page.get_by_text('已发送到电脑剪贴板', exact=False).wait_for()
        assert subprocess.check_output(['xclip', '-selection', 'clipboard', '-o'], env=env, timeout=4).decode() == text
        copied = '从电脑取回\n文件测试'
        owner = spawn('clip', 'xclip', '-selection', 'clipboard', '-quiet', '-i', stdin=subprocess.PIPE)
        owner.stdin.write(copied.encode())
        owner.stdin.close()
        page.context.grant_permissions(['clipboard-read', 'clipboard-write'], origin=url[:-1])
        page.evaluate('navigator.clipboard.writeText("phone fixture")')
        page.tap('#clipboard-get')
        page.get_by_text('已取回，', exact=False).wait_for()
        assert page.input_value('#clipboard-result') == copied
        assert page.evaluate('navigator.clipboard.readText()') == 'phone fixture'
        page.tap('#clipboard-receive')
        page.get_by_text('已复制到手机，', exact=False).wait_for()
        assert page.evaluate('navigator.clipboard.readText()') == copied
        assert page.input_value('#clipboard-text') == text
        assert page.is_hidden('#clipboard-preview')
        print('X11 → HTTPS relay → phone clipboard passed in one tap, preserving the draft.')
        # Deny even a user-activated write. Chromium's ordinary clipboard
        # grant also covers reads, so override just sanitized text writes.
        page.evaluate('navigator.clipboard.writeText("keep this")')
        session = page.context.new_cdp_session(page)
        permission = {'permission': {'name': 'clipboard-write', 'allowWithoutSanitization': False},
                      'browserContextId': session.send('Target.getTargetInfo')['targetInfo']['browserContextId'],
                      'origin': url[:-1]}
        session.send('Browser.setPermission', dict(permission, setting='denied'))
        page.tap('#clipboard-receive')
        page.get_by_text('未能自动复制', exact=False).wait_for()
        assert page.evaluate('navigator.clipboard.readText()') == 'keep this'
        assert page.input_value('#clipboard-result') == copied
        assert page.eval_on_selector('#clipboard-result',
                                     'el => el.selectionStart === 0 && el.selectionEnd === el.value.length')
        session.send('Browser.setPermission', dict(permission, setting='granted'))
        page.tap('#clipboard-copy')
        page.get_by_text('已复制到手机，', exact=False).wait_for()
        assert page.evaluate('navigator.clipboard.readText()') == copied
        session.detach()
        print('Denied browser clipboard write preserved local text and selected the preview for retry.')

        root = work / 'Downloads/JWM Remote'
        name = '我的文件.dat'
        payload = bytes(range(256)) * 3087
        attachment = {'name': name, 'mimeType': 'application/octet-stream', 'buffer': payload}
        page.set_input_files('#upload-picker', attachment)
        page.get_by_text(name + ' 已存入', exact=False).wait_for()
        assert (root / 'Inbox' / name).read_bytes() == payload
        page.set_input_files('#upload-picker', attachment)
        page.get_by_text('已有同名', exact=False).wait_for()
        (root / 'Outbox' / name).write_bytes(payload[::-1])
        (root / 'Outbox/link').symlink_to(work / 'relay.key')
        page.tap('#list-files')
        page.wait_for_selector('#outbox button')
        assert page.locator('#outbox button').count() == 1
        page.tap('#outbox button')
        with page.expect_download() as save:
            page.tap('#save-file')
        assert save.value.suggested_filename == name
        assert save.value.path().read_bytes() == payload[::-1]
        begin = request('files', {'op': 'begin', 'name': 'abort', 'size': 100}, 200)
        request('files', {'op': 'cancel', 'id': begin['id']}, 204)
        assert [p.name for p in (root / 'Inbox').iterdir()] == [name]
        page.tap('#close-info')
        page.tap('#details')
        page.tap('#transfer-tab')
        assert page.input_value('#clipboard-text') == ''
        assert page.input_value('#clipboard-result') == ''
        assert page.is_hidden('#save-file')
        assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
        page.tap('#close-info')
        page.tap('#disconnect')
        assert not errors, errors
        print('Private relay, bidirectional clipboard and file integrity, cancellation, path/size limits and cleanup passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--relay-binary')
    parser.add_argument('--test-tone', action='store_true', help='Requires an isolated Pulse server and jwm-private test sink')
    parser.add_argument('--test-wake', action='store_true', help='Run inside unshare -Ur with no ambient network access')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        run(args, Path(directory))
