#!/usr/bin/env python3
"""Check both packages and install the desktop helper only in disposable homes."""
import argparse
import filecmp
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import zipfile


def check_guides(folder):
    instructions = folder / 'README.zh-CN.md'
    assert '[加入新电脑和换机](docs/remote-onboarding.zh-CN.md)' in instructions.read_text()
    assert '[手机操作五终端](docs/terminal-remote.zh-CN.md)' in instructions.read_text()
    for guide in (instructions, *(folder / 'docs').glob('*.md')):
        links = re.findall(r'\]\(([^()\s]+)\)|src="([^"]+)"', guide.read_text())
        for md, html in links:
            path = (md or html).partition('#')[0]
            if not path or path.startswith(('https://', 'http://', 'mailto:')):
                continue
            assert (guide.parent / path).exists(), (guide, path)


def run(binary, work):
    builder = Path(__file__).with_name('package-remote.py').resolve()
    env = dict(PATH=os.environ['PATH'], HOME=str(work / 'Test user'), LC_ALL='C.UTF-8',
               XDG_STATE_HOME=str(work / 'state'), XDG_DATA_HOME=str(work / 'data'))
    # Never include unrelated files present beside a build or in the caller's home.
    (work / 'relay.key').write_text('test fixture')
    (work / 'paired.json').write_text('test fixture')
    executable = work / 'jwm-remote'
    shutil.copyfile(binary, executable)
    packaged = subprocess.run([sys.executable, '-I', builder, executable, '--output-dir', work],
                              cwd=work, env=env, text=True, capture_output=True, check=True, timeout=60)
    directory = Path(packaged.stdout.splitlines()[0])
    check_guides(directory)
    for role in ('desktop', 'relay'):
        archive = directory / f'jwm-{role}.zip'
        subprocess.run(['sha256sum', '-c', archive.with_suffix('.zip.sha256')], cwd=directory,
                       env=env, check=True, timeout=10)
        with zipfile.ZipFile(archive) as data:
            for name in data.namelist():
                assert name.startswith(f'{role}/') and '..' not in Path(name).parts
                assert not name.endswith(('.toml', '.json', '.key', '.jwmremote', '.jwminvite'))
            data.extractall(work)
        check_guides(work / role)
        assert filecmp.cmp(work / role / 'jwm-remote', executable, shallow=False)
    assert (work / 'relay/install-remote-relay.sh').is_file()
    assert (work / 'relay/jwm-remote-relay.service').is_file()
    assert not (work / 'relay/jterm-phone').exists()
    assert not (work / 'relay/jterm-phone.desktop').exists()

    def install(success=True):
        result = subprocess.run([sys.executable, '-I', work / 'desktop/install-remote-desktop.py'],
                                cwd=work, env=env, capture_output=True, text=True, timeout=15)
        assert (result.returncode == 0) == success, result.stdout + result.stderr

    home = Path(env['HOME'])
    installed = home / '.local/bin/jwm-remote'
    entry = work / 'data/applications/jwm-remote.desktop'
    phone = entry.with_name('jterm-phone.desktop')
    wizard = installed.with_name('jterm-phone')
    install()
    assert filecmp.cmp(installed, executable, shallow=False)
    assert stat.S_IMODE(installed.stat().st_mode) == 0o755
    assert f'Exec="{installed}" --notify pick' in entry.read_text()
    assert f'Exec="{installed}" --notify terminal access manage' in phone.read_text()
    assert stat.S_IMODE(wizard.stat().st_mode) == 0o755
    usage = subprocess.check_output([wizard, 'access', '--help'], env=env, text=True, timeout=10)
    assert 'manage' in usage and 'check' in usage
    for command in ('check', 'pause', 'resume', 'status'):
        usage = subprocess.check_output([wizard, command, '--help'], env=env, text=True, timeout=10)
        assert 'access ' + ('disable' if command == 'pause' else command) in usage
    if shutil.which('desktop-file-validate'):
        subprocess.run(['desktop-file-validate', entry, phone], check=True, env=env, timeout=10)
    inode = installed.stat().st_ino
    install()
    assert installed.stat().st_ino == inode
    assert not list((work / 'state/jwm').glob('remote-backup-*'))
    entry.write_text('# custom launcher')
    phone.write_text('# custom terminal menu')
    wizard.write_text('# personal script')
    installed.write_bytes(b'old build')
    install()
    assert entry.read_text() == '# custom launcher'
    assert phone.read_text() == '# custom terminal menu' and wizard.read_text() == '# personal script'
    backup, = (work / 'state/jwm').glob('remote-backup-*/jwm-remote')
    assert backup.read_bytes() == b'old build'
    assert not (home / '.config').exists()
    shutil.copyfile('/bin/true', work / 'desktop/jwm-remote')
    install(success=False)
    (work / 'desktop/jwm-remote').write_bytes(b'invalid executable')
    install(success=False)
    assert filecmp.cmp(installed, executable, shallow=False)
    installed.unlink()
    installed.symlink_to(work / 'relay.key')
    install(success=False)
    assert installed.is_symlink() and installed.read_text() == 'test fixture'
    if shutil.which('gio'):
        # Exercise GIO's field-code expansion without launching a real picker.
        # Use a private, display-less home whose name includes reserved chars.
        home = work / '桌面 50% %f $TERM'
        env.pop('XDG_DATA_HOME')
        env['HOME'] = str(home)
        helper = work / 'desktop/jwm-remote'
        helper.write_text('#!/bin/sh\nif [ "$1" = --version ]; then echo "jwm-remote test"; '
                          'elif [ "$*" = "terminal access --help" ]; then echo manage; '
                          'else printf "%s|" "$@" > "$HOME/args"; fi\n')
        install()
        entry = home / '.local/share/applications/jwm-remote.desktop'
        for launcher, expected in [(entry, '--notify|pick|'),
                                   (entry.with_name('jterm-phone.desktop'), '--notify|terminal|access|manage|')]:
            (home / 'args').unlink(missing_ok=True)
            subprocess.run(['gio', 'launch', launcher], env=env, cwd=work, check=True, timeout=10)
            for _ in range(100):
                if (home / 'args').exists() and (home / 'args').read_text() == expected:
                    break
                time.sleep(.02)
            else:
                raise AssertionError('The desktop launcher did not start the installed helper')
    print('Package contents, offline guides, checksums, launcher, backups and failure handling passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='jwm-test-package-') as name:
        run(args.binary.resolve(), Path(name))
