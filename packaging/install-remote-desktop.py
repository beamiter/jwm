#!/usr/bin/env python3
"""Install the X11 helper for the current desktop user. Never start a share."""
import argparse
import filecmp
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile


def location(name, default):
    path = Path(os.environ.get(name, ''))
    return path if path.is_absolute() else Path.home() / default


def launcher_text(template, binary):
    # A desktop entry has its own quoting rules. Exec is not a shell command.
    path = str(binary)
    if any(ord(c) < 32 for c in path):
        raise ValueError('unsupported control character in the home directory')
    quoted = ''.join(('\\' + c if c in '\\"$`' else c) for c in path)
    quoted = quoted.replace('\\', '\\\\').replace('%', '%%')
    # GIO checks the program name before expanding %% field codes. Keep a
    # literal percent in the argument vector instead of the executable token.
    prefix = '/usr/bin/env ' if '%' in path else ''
    lines = []
    for line in template.read_text(encoding='utf-8').splitlines():
        if line.startswith('TryExec='):
            continue
        if line.startswith('Exec='):
            line = f'Exec={prefix}"{quoted}" --notify pick'
        lines.append(line)
    return '\n'.join(lines) + '\n'


def install(source):
    if os.geteuid() == 0:
        raise SystemExit('Run as your desktop user without sudo.')
    binary = Path.home() / '.local/bin/jwm-remote'
    entry = location('XDG_DATA_HOME', '.local/share') / 'applications/jwm-remote.desktop'
    if binary.is_symlink() or (binary.exists() and not binary.is_file()):
        raise SystemExit(f'Cannot safely replace {binary}. Check your existing installation.')
    text = launcher_text(source / 'jwm-remote.desktop', binary)
    binary.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=binary.parent) as work:
        staged = Path(work) / 'jwm-remote'
        shutil.copyfile(source / 'jwm-remote', staged)
        staged.chmod(0o755)
        # Report incompatible architectures or missing libraries before replacing anything.
        version = subprocess.run([staged, '--version'], check=True, timeout=10,
                                 stdout=subprocess.PIPE, text=True).stdout.strip()
        if not version.startswith('jwm-remote '):
            raise SystemExit('Expected the JWM Remote desktop helper.')
        print(version)
        unchanged = os.access(binary, os.X_OK) and filecmp.cmp(staged, binary, shallow=False)
        if not unchanged and binary.exists():
            state = location('XDG_STATE_HOME', '.local/state') / 'jwm'
            state.mkdir(parents=True, exist_ok=True)
            backup = Path(tempfile.mkdtemp(prefix='remote-backup-', dir=state)) / 'jwm-remote'
            shutil.copy2(binary, backup)
            print(f'Previous version saved at {backup}')
        if not unchanged:
            os.replace(staged, binary)
    print(f'Installed {binary}')
    entry.parent.mkdir(parents=True, exist_ok=True)
    try:
        # Keep custom launchers, including locally selected command options.
        with entry.open('x', encoding='utf-8') as output:
            output.write(text)
    except FileExistsError:
        print(f'Existing launcher preserved at {entry}')
    print('Close and reopen any existing Remote Control panel to use this version.')
    print(f'Open Remote Control or run {shlex.quote(str(binary))} pick. Sharing settings are unchanged.')


if __name__ == '__main__':
    argparse.ArgumentParser(description=__doc__).parse_args()
    install(Path(__file__).resolve().parent)
