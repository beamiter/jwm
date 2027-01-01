#!/usr/bin/env python3
"""Bundle an existing Linux jwm-remote build for desktops and a headless relay."""
import argparse
import hashlib
from pathlib import Path
import posixpath
import re
import shutil
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parents[1]
GUIDES = (
    'docs/remote-packages.zh-CN.md',
    'docs/remote-onboarding.zh-CN.md', 'docs/remote-phone.zh-CN.md',
    'docs/terminal-remote.zh-CN.md',
    'docs/images/terminal-remote-machines.png', 'docs/images/terminal-remote-input.png',
    'docs/images/terminal-remote-keys.png',
    'docs/images/terminal-remote-open-window.png', 'docs/images/terminal-remote-open-tab.png',
    'docs/remote-relay-server.zh-CN.md', 'docs/remote-control.md',
    'docs/images/remote-onboarding-menu.png', 'docs/images/remote-onboarding-joined.png',
    'docs/images/remote-phone-details.png', 'docs/images/remote-phone-hub.png',
    'docs/images/remote-phone-devices.png', 'docs/images/remote-phone-transfer.png',
    'docs/images/remote-phone-pair.png', 'docs/images/remote-phone-zoom.png',
    'docs/images/remote-phone-direct.png', 'docs/images/remote-phone-locator.png',
    'docs/images/remote-phone-pad.png', 'docs/images/remote-phone-landscape.png',
    'docs/images/remote-phone-reading.png', 'docs/images/remote-phone-reading-tools.png',
    'docs/images/remote-phone-hd-zoom.png', 'docs/images/remote-phone-overview-zoom.png',
    'docs/third-party/jpeg-encoder/LICENSE-IJG', 'docs/third-party/jpeg-encoder/LICENSE-MIT',
    'docs/third-party/openh264/LICENSE', 'docs/third-party/str0m/LICENSE-MIT',
)


def source_link(match):
    dest = match[1]
    if dest.startswith(('#', 'https://', 'http://', 'mailto:')):
        return match[0]
    path = posixpath.normpath('docs/' + dest.partition('#')[0])
    if path in GUIDES or any(name.startswith(path + '/') for name in GUIDES):
        return match[0]
    return '](https://github.com/beamiter/jwm/blob/master/' + posixpath.normpath('docs/' + dest) + ')'


def guides(folder):
    # Keep the operational guides and screenshots together even when someone
    # receives just one ZIP. References to the source tree stay online.
    for path in GUIDES:
        target = folder / path
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.suffix == '.md':
            text = (ROOT / path).read_text(encoding='utf-8')
            text = re.sub(r'\]\(([^()\s]+)\)', source_link, text)
            target.write_text(text, encoding='utf-8')
        else:
            shutil.copyfile(ROOT / path, target)
    instructions = (folder / 'docs/remote-packages.zh-CN.md').read_text(encoding='utf-8')
    instructions = re.sub(r'\]\((remote-|terminal-remote\.)', r'](docs/\1', instructions)
    (folder / 'README.zh-CN.md').write_text(instructions, encoding='utf-8')


def bundle(folder, role, binary, files):
    # An explicit manifest keeps the upload independent of keys, local config
    # and old artifacts in either the source or build directory.
    archive = folder / f'jwm-{role}.zip'
    with zipfile.ZipFile(archive, 'x', compression=zipfile.ZIP_DEFLATED) as output:
        output.write(binary, f'{role}/jwm-remote')
        output.write(ROOT / 'LICENSE', f'{role}/LICENSE')
        for path in ('README.zh-CN.md', *GUIDES):
            output.write(folder / path, f'{role}/{path}')
        for filename in files:
            output.write(ROOT / 'packaging' / filename, f'{role}/{filename}')
        if role == 'desktop':
            output.write(ROOT / 'scripts/jterm-phone', f'{role}/jterm-phone')
    with zipfile.ZipFile(archive) as check:
        if check.testzip() is not None:
            raise OSError('Failed archive integrity check')
    digest = hashlib.sha256()
    with archive.open('rb') as data:
        for chunk in iter(lambda: data.read(1024 * 1024), b''):
            digest.update(chunk)
    archive.with_suffix('.zip.sha256').write_text(f'{digest.hexdigest()}  {archive.name}\n')
    print(f'{archive.name}  {digest.hexdigest()}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path, help='Linux jwm-remote executable, normally built with remote-direct')
    parser.add_argument('--server-binary', type=Path, help='Separate build if the server needs different libraries')
    parser.add_argument('--output-dir', type=Path, default=ROOT / 'target/remote-relay')
    args = parser.parse_args()
    server = args.server_binary or args.binary
    for executable in (args.binary, server):
        with executable.open('rb') as data:
            if data.read(4) != b'\x7fELF':
                parser.error(f'{executable} is not a Linux executable')
    args.output_dir.mkdir(parents=True, exist_ok=True)
    folder = Path(tempfile.mkdtemp(prefix='JWM-Remote-', dir=args.output_dir))
    print(folder)
    guides(folder)
    bundle(folder, 'desktop', args.binary, (
        'jwm-remote.desktop', 'jterm-phone.desktop', 'install-remote-desktop.py',
    ))
    bundle(folder, 'relay', server, ('jwm-remote-relay.service', 'install-remote-relay.sh'))


if __name__ == '__main__':
    main()
