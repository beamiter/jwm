#!/usr/bin/env python3
"""Exercise real Files content search, local root consent, and guarded desktop opening."""
import argparse
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time

TITLE = 'JWM Files · 搜索内容'
MENU = '搜索内容…'


def wait(predicate, description):
    deadline = time.monotonic() + 13
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(.05)
    raise AssertionError(description)


def fixtures(root):
    from PIL import Image
    left, right = root / 'notes and images', root / 'local media'
    left.mkdir()
    right.mkdir()
    note = left / 'jot.md'
    note.write_text('# Quartz notebook\nSharedmaker nebula and 云图.\n')
    photo = left / 'capture.jpg'
    exif = Image.Exif()
    exif[271], exif[272] = 'Sharedmaker', 'Orchid camera'
    Image.new('RGB', (80, 60), (225, 85, 35)).save(photo, exif=exif)
    audio, video = right / 'track.wav', right / 'screen.mp4'
    subprocess.run(['ffmpeg', '-v', 'error', '-nostdin', '-f', 'lavfi', '-i',
                    'sine=frequency=440:duration=0.5', '-c:a', 'pcm_s16le',
                    '-metadata', 'title=Aurora song', '-metadata', 'artist=Sharedmaker',
                    audio], check=True, timeout=20)
    subprocess.run(['ffmpeg', '-v', 'error', '-nostdin', '-f', 'lavfi', '-i',
                    'color=blue:size=160x90:rate=20:duration=0.5', '-c:v', 'libx264',
                    '-pix_fmt', 'yuv420p', '-movflags', '+faststart',
                    '-metadata', 'title=Sharedmaker prism', video], check=True, timeout=20)
    outside = root / 'outside.md'
    outside.write_text('# Not indexed\nescape-mark unapproved scope.')
    (left / 'escape.md').symlink_to(outside)
    return left, right, note, photo, audio, video


def desktop_handler(root):
    home = Path(os.environ['HOME'])
    data, config = home / 'data/applications', home / 'config'
    data.mkdir(parents=True)
    config.mkdir()
    receipt = root / 'opened'
    app = root / 'record.py'
    app.write_text(
        "import json, pathlib, sys, urllib.parse\n"
        "value = sys.argv[2]\n"
        "url = urllib.parse.urlsplit(value)\n"
        "assert not url.scheme or url.scheme == 'file' and not url.netloc\n"
        "path = pathlib.Path(urllib.parse.unquote(url.path) if url.scheme else value)\n"
        "with pathlib.Path(sys.argv[1]).open('a') as out:\n"
        "    out.write(json.dumps({'uri': path.as_uri(), 'text': path.read_text()})+'\\n')\n"
    )
    (data / 'org.jwm.Test.Content.desktop').write_text(
        '[Desktop Entry]\nType=Application\nName=Owned Content Test\n'
        f'Exec=/usr/bin/python3 "{app}" "{receipt}" %u\nMimeType=text/plain;text/markdown;\n')
    (config / 'mimeapps.list').write_text(
        '[Default Applications]\ntext/markdown=org.jwm.Test.Content.desktop;\n'
        'text/plain=org.jwm.Test.Content.desktop;\n')
    return receipt


def run(args, root):
    import pyatspi
    from gi.repository import GLib

    if os.environ.get('JWM_CONTENT_SEARCH_TEST_OWNED') != '1':
        raise RuntimeError('Run this test in its own X11, D-Bus and home')
    left, right, note, photo, audio, video = fixtures(root)
    receipt = desktop_handler(root)
    logs = root / 'files.log'
    database = Path(os.environ['XDG_STATE_HOME']) / 'jwm/content-index/content.sqlite'
    with logs.open('wb') as trace:
        files = subprocess.Popen([args.files, '--', left], stdout=trace, stderr=trace)

        def nodes():
            pending = [pyatspi.Registry.getDesktop(0)]
            results = []
            while pending and len(results) < 1500:
                node = pending.pop()
                if node is None:
                    continue
                try:
                    role = node.getRoleName()
                    if role == 'desktop frame' or node.get_process_id() == files.pid:
                        pending.extend(node[i] for i in range(min(node.childCount, 256)))
                        results.append((node, node.name or '', role))
                except (GLib.Error, IndexError):
                    pass
            assert files.poll() is None, 'Files exited'
            return results

        def find(label, roles=None, prefix=False):
            return next((node for node, name, role in nodes()
                         if (name.startswith(label) if prefix else name in (label, label + ' ' + label))
                         and (roles is None or role in roles)), None)

        def window(pattern):
            result = subprocess.run(['xdotool', 'search', '--onlyvisible', '--name', pattern],
                                    capture_output=True, text=True, timeout=3)
            return result.stdout.splitlines()[0] if result.returncode == 0 else None

        def keys(target, *args):
            subprocess.run(['xdotool', 'windowraise', target, 'windowfocus', '--sync', target,
                            *args], check=True, timeout=4)

        def press(label, pointer=False):
            def active():
                node = find(label)
                try:
                    return node if node and node.getState().contains(pyatspi.STATE_SENSITIVE) else None
                except GLib.Error:
                    return None
            node = wait(active, f'Missing control {label}')
            if not pointer and node.queryAction().nActions:
                assert node.queryAction().doAction(0)
            else:
                dialog = window(TITLE) if label != '操作' else None
                target = dialog or wait(lambda: window('^JWM Files'), 'Missing Files window')
                rect = node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
                assert rect.width > 0 and rect.height > 0
                keys(target, 'mousemove', '--window', target, str(rect.x + rect.width // 2),
                     str(rect.y + rect.height // 2), 'click', '1')

        def dialog():
            press('操作', pointer=True)
            press(MENU)
            return wait(lambda: window(TITLE), 'Search dialog did not open')

        def set_query(target, term, matched):
            keys(target, 'key', 'ctrl+a')
            if term.isascii():
                keys(target, 'type', '--clearmodifiers', '--', term)
            else:
                subprocess.run(['xclip', '-selection', 'clipboard'], input=term.encode(),
                               check=True, timeout=3)
                keys(target, 'key', 'ctrl+v')
            wait(lambda: find(matched, prefix=True), f'No result count for {term}')

        def select_row(title):
            item = wait(lambda: find(title), f'No result {title}')
            while item.getRoleName() != 'list item':
                item = item.parent
                assert item is not None
            assert item.parent.querySelection().selectChild(item.getIndexInParent())

        def go(path):
            target = wait(lambda: window('^JWM Files'), 'Browser window missing')
            keys(target, 'key', 'ctrl+l')
            keys(target, 'type', '--clearmodifiers', '--', str(path))
            keys(target, 'key', 'Return')
            wait(lambda: window('JWM Files.*local media'), 'Second directory did not open')

        try:
            wait(lambda: window('^JWM Files'), 'Browser did not start')
            current = dialog()
            wait(lambda: find('启用当前文件夹后可搜索', prefix=True), 'Search was enabled without consent')
            press('启用并索引当前文件夹')
            wait(lambda: find('1 个已启用文件夹 · 2 项匹配'), 'First scope did not index')
            set_query(current, 'nebula 云图', '1 个已启用文件夹 · 1 项匹配')
            wait(lambda: find('Quartz notebook'), 'Markdown body did not match')
            set_query(current, 'Orchid', '1 个已启用文件夹 · 1 项匹配')
            wait(lambda: find(photo.name), 'EXIF camera did not match')
            set_query(current, 'escape-mark', '1 个已启用文件夹 · 0 项匹配')
            press('关闭')
            wait(lambda: not window(TITLE), 'Dialog did not close')
            go(right)
            current = dialog()
            press('启用并索引当前文件夹')
            wait(lambda: find('2 个已启用文件夹 · 4 项匹配'), 'Second scope did not index')
            set_query(current, 'Sharedmaker', '2 个已启用文件夹 · 4 项匹配')
            for name in ('Quartz notebook', photo.name, 'Aurora song', 'Sharedmaker prism'):
                wait(lambda name=name: find(name), f'Federated result missing {name}')
            press('更新当前文件夹索引')
            wait(lambda: find('已索引 2 项 · 复用 2 项 · 无法读取 0 项'), 'Versioned scan did not reuse media')
            assert database.is_file() and database.stat().st_mode & 0o777 == 0o600

            writer_code = "import sqlite3,sys,time\nc=sqlite3.connect(sys.argv[1]);c.execute('BEGIN IMMEDIATE');c.execute('DELETE FROM docs');print('uncommitted',flush=True);time.sleep(150)"
            writer = subprocess.Popen([sys.executable, '-c', writer_code, database], stdout=subprocess.PIPE)
            try:
                readable, _, _ = select.select([writer.stdout], [], [], 6)
                assert readable and writer.stdout.readline() == b'uncommitted\n'
            finally:
                if writer.poll() is None:
                    writer.kill()
                writer.wait(timeout=5)
            set_query(current, 'Aurora', '2 个已启用文件夹 · 1 项匹配')
            wait(lambda: find('Aurora song'), 'Uncommitted database work hid a previous entry')

            set_query(current, 'nebula', '2 个已启用文件夹 · 1 项匹配')
            select_row('Quartz notebook')
            press('打开')
            wait(lambda: receipt.exists() and receipt.stat().st_size, 'Default handler did not open the verified note')
            opened = json.loads(receipt.read_text())
            assert opened['uri'] == note.as_uri() and 'Sharedmaker nebula' in opened['text'], opened
            wait(lambda: not window(TITLE), 'Dialog did not close after verified opening')
            current = dialog()
            set_query(current, 'nebula', '2 个已启用文件夹 · 1 项匹配')
            select_row('Quartz notebook')
            replacement = note.with_suffix('.new')
            replacement.write_text('Replacement file')
            replacement.replace(note)
            press('打开')
            wait(lambda: find('无法打开结果', prefix=True), 'Replaced path was accepted')
            assert receipt.read_text().splitlines() == [json.dumps(opened)]

            press('撤销所选文件夹索引')
            wait(lambda: find('已移除所选文件夹的内容索引。'), 'Consent was not revoked')
            set_query(current, 'Sharedmaker', '1 个已启用文件夹 · 2 项匹配')
            assert audio.is_file() and video.is_file() and photo.is_file()
            retired = root / 'retired scope'
            left.rename(retired)
            press('撤销所选文件夹索引')
            wait(lambda: find('启用当前文件夹后可搜索', prefix=True), 'Unavailable root could not be revoked')
            assert (retired / photo.name).is_file()
            print(json.dumps({
                'types_indexed': ['Markdown', 'EXIF', 'audio tags', 'video tags'],
                'explicit_local_roots': 2, 'mixed_search': True, 'version_reuse': True,
                'symlink_excluded': True, 'killed_wal_writer_recovered': True,
                'default_handler_verified': True, 'replacement_refused': True,
                'opt_out_preserved_sources': True, 'unavailable_root_revoked': True,
                'display': 'owned GTK X11',
            }), flush=True)
        except Exception:
            if receipt.exists():
                print('Owned handler receipt:', receipt.read_text(errors='replace'), file=sys.stderr)
            if files.poll() is None:
                print([(name, role) for _, name, role in nodes() if name][:160], file=sys.stderr)
            print(logs.read_text(errors='replace'), file=sys.stderr)
            raise
        finally:
            if files.poll() is None:
                files.terminate()
                try:
                    files.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    files.kill()
                    files.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--files', type=Path, required=True)
    parser.add_argument('--owned-session', type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.owned_session:
        run(args, args.owned_session)
        return
    with tempfile.TemporaryDirectory(prefix='jwm-content-search-') as directory:
        root = Path(directory)
        home, runtime = root / 'home', root / 'runtime'
        home.mkdir(mode=0o700)
        runtime.mkdir(mode=0o700)
        env = dict(os.environ, HOME=str(home), XDG_STATE_HOME=str(home/'state'),
                   XDG_CONFIG_HOME=str(home/'config'), XDG_DATA_HOME=str(home/'data'),
                   XDG_CACHE_HOME=str(home/'cache'), XDG_RUNTIME_DIR=str(runtime),
                   GDK_BACKEND='x11', GIO_USE_VFS='local', GTK_USE_PORTAL='0',
                   GTK_A11Y='atspi', NO_AT_BRIDGE='0', JWM_CONTENT_SEARCH_TEST_OWNED='1')
        for name in ('DISPLAY', 'XAUTHORITY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET',
                     'DBUS_SESSION_BUS_ADDRESS', 'AT_SPI_BUS_ADDRESS'):
            env.pop(name, None)
        subprocess.run(['xvfb-run', '-a', '-s', '-screen 0 1280x900x24 -nolisten tcp',
                        'dbus-run-session', '--', sys.executable, __file__, '--files',
                        args.files.resolve(strict=True), '--owned-session', root],
                       env=env, timeout=160, check=True)


if __name__ == '__main__':
    main()
