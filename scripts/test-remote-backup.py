#!/usr/bin/env python3
"""Exercise controller migration with disposable keys, homes, relay and X server."""
import argparse
import json
import os
import re
import secrets
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path


def main(binary, work, screenshots, jwm):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(XDG_RUNTIME_DIR=str(work), XDG_CACHE_HOME=str(work / 'cache'))

    def switch(name, theme):
        home = work / name
        config = home / '.config'
        (config / 'jwm').mkdir(parents=True, exist_ok=True)
        env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), XDG_STATE_HOME=str(home / 'state'))
        template = config / 'jwm' / 'config_x11.toml'
        if jwm and not template.exists():
            subprocess.run([jwm, '--gen-config'], env=env, check=True, timeout=12, capture_output=True)
            template.write_text(re.sub(r'^ui_theme = ".*"$', f'ui_theme = "{theme}"',
                                       template.read_text(), count=1, flags=re.MULTILINE))
        return config / 'jwm'

    password = secrets.token_hex(12)
    protected = [password]

    def cli(*args, phrase=None, ok=True):
        result = subprocess.run([binary, *args], input=phrase, text=True, capture_output=True,
                                env=env, timeout=60)
        assert not any(key in result.stdout + result.stderr for key in protected)
        assert (result.returncode == 0) == ok, (args, result.stderr)
        return result.stdout if ok else result.stderr

    def stop(process):
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)

    def send(*args):
        return subprocess.run(['xdotool', *args], env=env, text=True, capture_output=True,
                              check=True, timeout=10).stdout.strip()

    def dialog(title):
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if picker.poll() is not None:
                raise RuntimeError('picker unexpectedly exited')
            try:
                window = send('getwindowfocus', '-f')
                if send('getwindowname', window) == title:
                    if screenshots:
                        subprocess.run(['import', '-window', window, str(screenshots / f'{title}.png')],
                                       env=env, check=True, timeout=10)
                    return window
            except subprocess.CalledProcessError:
                pass
            time.sleep(.04)
        raise TimeoutError(title)

    def enter(value):
        send('type', '--delay', '6', value)
        send('key', 'Return')

    def launch(screen):
        server = subprocess.Popen(['Xvfb', '-displayfd', '1', '-screen', '0', screen,
                                   '-nolisten', 'tcp', '-noreset'], env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True)
        cleanup.callback(stop, server)
        number = server.stdout.readline().strip()
        assert number.isdigit()
        env['DISPLAY'] = ':' + number
        process = subprocess.Popen([binary, 'pick'], env=env, stderr=subprocess.PIPE, text=True)
        cleanup.callback(stop, process)
        return process

    def close():
        dialog('Remote Control')
        send('key', 'Escape')
        assert picker.wait(timeout=10) == 0
        messages = picker.stderr.read()
        assert not any(key in messages for key in protected)

    with ExitStack() as cleanup:
        source = switch('source', 'glass')
        keys = source / 'remote'
        keys.mkdir(mode=0o700)
        for key in ('relay', 'desktop', 'other'):
            path = keys / (key + '.key')
            cli('keygen', '--output', path)
            protected.append(path.read_text().strip())
        relay = subprocess.Popen([binary, 'relay', '--relay-key-file', keys / 'relay.key',
                                  '--listen', '127.0.0.1:0'], env=env, text=True, stderr=subprocess.PIPE)
        cleanup.callback(stop, relay)
        address = re.search(r'relay listening on (\S+)', relay.stderr.readline())[1]
        cli('profile', 'init')
        cli('profile', 'save', 'desk-a', '--', 'connect', '--relay', 'A@' + address,
            '--key-file', keys / 'other.key', '--grab-input', '--clipboard', '--display', ':77')
        cli('profile', 'save', 'desk-b', '--', 'connect', '--relay', 'B@' + address,
            '--quality', 'balanced', '--view-only')
        cli('profile', 'save', 'skip-lan', '--', 'connect', '127.0.0.1:1', '--view-only')
        archive = work / 'portable.jwmremote'
        cli('backup', archive, phrase='short', ok=False)
        assert not archive.exists()
        cli('backup', archive, phrase=password)
        sealed = archive.read_bytes()
        assert archive.stat().st_mode & 0o777 == 0o600
        assert not any(s.encode() in sealed for s in [*protected, 'desk-a', address])
        cli('backup', archive, phrase=password, ok=False)
        assert archive.read_bytes() == sealed
        dest = switch('destination', 'glass-dark')
        cli('restore', archive, phrase=secrets.token_hex(12), ok=False)
        broken = work / 'broken.jwmremote'
        broken.write_bytes(sealed[:-1] + bytes([sealed[-1] ^ 1]))
        cli('restore', broken, phrase=password, ok=False)
        assert not (dest / 'remote').exists()
        output = cli('restore', archive, phrase=password)
        assert output.count(' ·  offline') == 2, output
        assert 'relay authentication: ok' in cli('doctor', '--relay')
        assert '0 newly added' in cli('restore', archive, '--offline', phrase=password)
        assert cli('profile', 'list').splitlines() == ['desk-a', 'desk-b']
        for ident, key in [('A', 'other'), ('B', 'desktop')]:
            path = dest / 'remote' / 'hosts' / (ident + '.key')
            assert path.read_bytes() == (keys / (key + '.key')).read_bytes()
            assert path.stat().st_mode & 0o777 == 0o600
            item = json.loads(cli('profile', 'show', 'desk-' + ident.lower()))
            assert item['connection']['key_file'] == str(path)
            assert item['viewer']['clipboard'] is False
            assert item['viewer']['display'] is None
            assert item['viewer']['view_only'] == (ident == 'B')
            if ident == 'B':
                assert item['viewer']['quality'] == 'balanced'
        assert not (dest / 'remote' / 'desktop.key').exists()
        assert not (dest.parent / 'systemd').exists()

        switch('source', 'glass')
        picker = launch('1280x800x24')
        window = dialog('Remote Control')
        send('mousemove', '--window', window, '780', '30', 'mousedown', '1',
             'mousemove', '--window', window, '610', '65', 'mouseup', '1')
        dialog('Remote Control')
        send('mousemove', '--window', window, '780', '30', 'click', '1')
        dialog('Back up connections')
        enter(password)
        dialog('Confirm passphrase')
        enter(password)
        dialog('Backup saved')
        send('key', 'Return')
        close()
        exported, = (Path(env['HOME']) / 'Downloads').glob('*.jwmremote')
        assert exported.read_bytes() != sealed
        fresh = switch('fresh', 'glass-dark')
        downloads = Path(env['HOME']) / 'Downloads'
        downloads.mkdir()
        exported.rename(downloads / exported.name)
        picker = launch('640x480x24')
        for confirm in [False, True]:
            dialog('Remote Control')
            send('key', 'ctrl+r')
            dialog('Restore connections')
            send('key', 'Return')
            dialog('Unlock backup')
            if not confirm:
                enter('incorrect-passphrase')
                dialog('Could not unlock backup')
                send('key', 'Tab', 'Return')
                dialog('Unlock backup')
            enter(password)
            dialog('Restore connections?')
            if not confirm:
                send('key', 'Return')
                dialog('Remote Control')
                assert not (fresh / 'remote').exists()
                continue
            send('key', 'Tab', 'Return')
            dialog('Connections restored')
            send('key', 'Return')
        close()
        assert cli('profile', 'list').splitlines() == ['desk-a', 'desk-b']
        assert 'relay authentication: ok' in cli('doctor', '--relay')
        stop(relay)
        assert 'Saved locally' in cli('restore', archive, phrase=password)
        assert 'desk-a' in cli('profile', 'list')
        print('Encrypted transfer, credential checks, cancellation, pointer and keyboard restore passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--screenshots', type=Path)
    parser.add_argument('--jwm', type=Path, help='generate complete light and dark JWM config fixtures')
    args = parser.parse_args()
    if args.screenshots:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='jwm-remote-backup-') as name:
        main(args.binary.resolve(), Path(name), args.screenshots, args.jwm)
