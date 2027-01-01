#!/usr/bin/env python3
"""Verify automatic, ambiguous, cancelled and explicit LAN selection in private networks.

Requires Linux unprivileged user/network namespaces, iproute2, Xvfb, xdotool,
ImageMagick, python-xlib, Pillow and zxing-cpp. No real interface is changed.
"""
import argparse
from contextlib import ExitStack
from io import BytesIO
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
TOOLS = runpy.run_path(str(HERE / 'test-remote-phone.py'))
WIFI = '192.168.42.10:48222'
BRIDGE = '172.17.0.1:48222'
CHOOSER = '选择与手机同一网络的电脑地址'
# Run all ip commands *inside* the unshare, never in the test driver's network.
SETUP = """
ip link set lo up
ip link add wifi0 type dummy
ip addr add 192.168.42.10/24 dev wifi0
ip link set wifi0 up
ip link add bridge0 type veth peer name peer
ip addr add 172.17.0.1/16 dev bridge0
ip link set bridge0 up
"$@" --case disconnected
"$@" --case compact
ip link set peer up
"$@" --case both
"""


def check(binary, work, case):
    from PIL import Image
    from Xlib import X, display, error
    import zxingcpp
    with ExitStack() as cleanup:
        server, screen = TOOLS['launch'](geometry='320x240x24' if case == 'compact' else '1280x800x24')
        cleanup.callback(TOOLS['stop'], server)
        env = dict(PATH=os.environ['PATH'], DISPLAY=screen, XDG_RUNTIME_DIR=str(work),
                   HOME=str(work), XDG_SESSION_TYPE='x11', LANG='C.UTF-8')
        args = [binary, 'terminal', 'serve', '--name', 'test-pc', '--apps', 'all',
                '--allow-lan', '--allow-input']
        conn = display.Display(screen)
        cleanup.callback(conn.close)
        atom = conn.intern_atom('_NET_WM_NAME')

        def window(title):
            for item in conn.screen().root.query_tree().children:
                try:
                    prop = item.get_full_property(atom, X.AnyPropertyType)
                    if prop and prop.value == title.encode() and item.get_attributes().map_state == X.IsViewable:
                        return str(item.id)
                except error.BadWindow:
                    continue

        def press(name, *keys):
            subprocess.run(['xdotool', 'windowfocus', name, 'key', '--clearmodifiers', *keys],
                           check=True, env=env, timeout=5)

        def duplicate(original, expected):
            def listeners():
                return {p.name: p.stat().st_ino for p in (work / 'jterm-remote-v1').glob('*.sock')}

            before = listeners()
            assert len(before) == 5
            ip = expected.split(':')[0]
            for addr, title, hint in [(expected, '共享端口已被占用', '--listen ' + ip + ':0'),
                                      (ip + ':48223', '已有终端共享', 'terminal access status')]:
                other = subprocess.Popen([*args, '--listen', addr, '--gui'], stdin=subprocess.DEVNULL,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, cwd=work, env=env)
                cleanup.callback(TOOLS['stop'], other)
                dialog = TOOLS['wait_for'](title, lambda: window(title), server, other)
                if addr != expected:
                    # The failed command must not keep the second port while
                    # its dialog waits for the user to dismiss it.
                    with socket.socket() as available:
                        available.bind((ip, 48223))
                press(dialog, 'Escape')
                _, error = other.communicate(timeout=6)
                assert other.returncode and hint.encode() in error
                assert original.poll() is None and listeners() == before

        def verify(expected, choose=None, explicit=False):
            cmd = [*args, '--gui']
            if explicit:
                cmd += ['--listen', expected]
            process = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                       cwd=work, env=env)
            cleanup.callback(TOOLS['stop'], process)
            if choose:
                name = TOOLS['wait_for'](CHOOSER, lambda: window(CHOOSER), server, process)
                assert not list((work / 'jterm-remote-v1').glob('*.sock'))
                assert window('JTerm Remote') is None
                press(name, *choose)
                if expected is None:
                    assert process.wait(timeout=6) == 0
                    assert not list((work / 'jterm-remote-v1').glob('*.sock'))
                    return
            name = TOOLS['wait_for']('test QR window', lambda: window('JTerm Remote'), server, process)

            def decoded():
                png = subprocess.check_output(['import', '-window', name, 'png:-'], env=env, timeout=5)
                result = zxingcpp.read_barcode(Image.open(BytesIO(png)).convert('RGB'))
                return result.text if result else None

            url = TOOLS['wait_for']('test QR', decoded, server, process)
            assert url == f'https://{expected}/connect', 'unexpected private address in test QR'
            if case == 'disconnected':
                duplicate(process, expected)
                # X11 can deliver Expose to the first window only after the
                # second process exits. Wait for its QR to be painted again,
                # and require the very same window, URL and listening sockets.
                assert window('JTerm Remote') == name
                restored = TOOLS['wait_for']('original QR repaint', decoded, server, process)
                assert restored == url and window('JTerm Remote') == name
                print('PASS  duplicate address and app explanations leave the first share intact', flush=True)
            press(name, 'Escape')
            assert process.wait(timeout=8) == 0

        if case == 'compact':
            verify(WIFI)
            print('PASS  compact 320x240 window has a readable QR code', flush=True)
        elif case == 'disconnected':
            verify(WIFI)
            print('PASS  ignored administratively up interface without carrier', flush=True)
        else:
            result = subprocess.run([*args, '--pair-file', work / 'unexpected'], env=env,
                                    capture_output=True, timeout=6, cwd=work)
            assert result.returncode and not (work / 'unexpected').exists()
            for addr in [WIFI, BRIDGE]:
                assert ('--listen ' + addr).encode() in result.stderr
            verify(None, ['Escape'])
            verify(WIFI, ['Down', 'Return'])
            verify(BRIDGE, ['Return'])
            verify(WIFI, explicit=True)
            print('PASS  ambiguous CLI guidance, cancel before share, select either network, explicit address')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--case', choices=('disconnected', 'compact', 'both'), help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not __debug__:
        parser.error('test requires Python without -O')
    if not args.case:
        return subprocess.call(['unshare', '--user', '--map-current-user', '--net', '--keep-caps',
                                'sh', '-ec', SETUP, 'sh', sys.executable, '-IB', str(Path(__file__).resolve()),
                                str(args.binary.resolve())])
    with tempfile.TemporaryDirectory(prefix='test-terminal-lan-') as name:
        check(args.binary.resolve(), Path(name), args.case)
    return 0


if __name__ == '__main__':
    os.umask(0o077)
    sys.exit(main())
