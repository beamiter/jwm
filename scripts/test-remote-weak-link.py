#!/usr/bin/env python3
"""Measure visible frame age and clipboard delivery on two private Xvfb displays.

Uses only temporary keys, loopback TCP and synthetic pixels. The proxy models
serialization and overlapping propagation delays, not physical packet loss.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import threading
import time

from Xlib import X, display, protocol

HERE = Path(__file__).resolve().parent
launch = runpy.run_path(str(HERE / 'test-remote-viewer-e2e.py'))['launch']
clipboard = runpy.run_path(str(HERE / 'test-remote-managed-clipboard.py'))
stop, wait_for = clipboard['stop'], clipboard['wait_for']
WIDTH, HEIGHT, FPS = 640, 360, 30


class Scene:
    """One source-side CopyArea per frame, with a 16-bit marker and its inverse."""

    def __init__(self, screen, rows):
        self.screen = screen
        self.root = screen.screen().root
        self.frame = self.root.create_pixmap(WIDTH, HEIGHT, 24)
        self.scroll = self.root.create_pixmap(WIDTH, 2 * HEIGHT, 24)
        self.gc = self.root.create_gc(foreground=0x152134, graphics_exposures=False)
        self.scroll.fill_rectangle(self.gc, 0, 0, WIDTH, HEIGHT * 2)
        for row in range(HEIGHT // 18):
            self.gc.change(foreground=[0xfffcf5, 0x96bfcc, 0x79dbad][row % 3])
            self.scroll.draw_text(self.gc, 10, row * 18 + 14,
                                  f'{row:02d}    tests    source    frame    ' + 'abcdef0123456789 ' * 4)
        self.scroll.copy_area(self.gc, self.scroll, 0, 0, WIDTH, HEIGHT, 0, HEIGHT)
        self.rows = rows
        self.frame.copy_area(self.gc, self.scroll, 0, 0, WIDTH, HEIGHT, 0, 0)
        self.draw(0)

    def draw(self, seq):
        self.frame.copy_area(self.gc, self.scroll, 0, (seq * 5) % HEIGHT,
                             WIDTH, self.rows, 0, 0)
        self.gc.change(foreground=0)
        self.frame.fill_rectangle(self.gc, 0, 0, 256, 32)
        self.gc.change(foreground=0xffffff)
        self.frame.poly_fill_rectangle(self.gc, [
            (i * 16, 0 if seq & (1 << i) else 16, 16, 16) for i in range(16)])
        self.root.copy_area(self.gc, self.frame, 0, 0, WIDTH, HEIGHT, 0, 0)
        self.screen.sync()


def sample(window):
    data = window.get_image(0, 8, 256, 17, X.ZPixmap, 0xffffffff).data
    seq = 0
    for i in range(16):
        pos = 4 * (i * 16 + 8)
        a, b = data[pos], data[16 * 256 * 4 + pos]
        if abs(a - b) < 120:
            return None
        seq |= int(a > b) << i
    return seq


def distribution(values):
    if not values:
        raise RuntimeError('no usable observations')
    ordered = sorted(values)
    return {key: round(ordered[math.ceil(len(ordered) * q) - 1] * 1000, 2)
            for key, q in [('p50', .50), ('p95', .95), ('max', 1.)]}


def measure(scene, window, start, warmup, seconds, actors, copies):
    sent = [start]
    arrivals, ages = [], []
    last = 0
    while (now := time.monotonic()) < start + warmup + seconds:
        if any(actor.poll() is not None for actor in actors):
            raise RuntimeError('session ended while measuring visible pixels')
        if copies is not None and copies.done():
            copies.result()
        if now >= start + len(sent) / FPS:
            sent.append(now)
            scene.draw(len(sent) - 1)
        seq = sample(window)
        shown = time.monotonic()
        if seq is not None and last < seq < len(sent):
            last = seq
            if shown >= start + warmup:
                arrivals.append(shown)
                ages.append(shown - sent[seq])
        time.sleep(.004)
    gaps = [b - a for a, b in zip(arrivals, arrivals[1:])]
    if not gaps:
        raise RuntimeError('fewer than two distinct frames arrived during measurement')
    # Count freezes at the boundaries too, even if the final frame is still in flight.
    longest = max([arrivals[0] - start - warmup, start + warmup + seconds - arrivals[-1], *gaps])
    wait_for('final source pixels', lambda: sample(window) == len(sent) - 1,
             *actors, timeout=8)
    return {'frames': len(ages), 'visible_fps': round(len(ages) / seconds, 2),
            'age_ms': distribution(ages), 'gap_ms': distribution(gaps),
            'longest_freeze_ms': round(longest * 1000, 2),
            'source_frames': len(sent) - 1}


def copy_bursts(remote, local, actors, begin, end, count, cancelled, fixture):
    if cancelled.wait(max(0, begin - time.monotonic())):
        return []

    results = []
    for i in range(count):
        if cancelled.is_set():
            break
        source, destination = (local, remote) if i % 2 == 0 else (remote, local)
        if fixture is not None:
            source.copy((fixture.as_uri() + '\r\n').encode(), 'text/uri-list')
            time.sleep(.05)
        for n in range(5):
            source.copy(f'burst {i} item {n} 文本'.encode())
        value = (f'final {i} 🐚\n'.encode() * 512)
        started = time.monotonic()
        owner = source.copy(value)
        # A paste can wait for the old transfer to drain before the new
        # selection arrives. Keep that wait in the end-to-end sample.
        timeout = 20 if fixture is not None else 3
        wait_for('last UTF-8 copy', lambda: destination.paste(timeout=timeout) == value,
                 *actors, owner, timeout=max(timeout, 12))
        elapsed = time.monotonic() - started
        time.sleep(.25)
        if destination.paste() != value or source.paste() != value:
            raise RuntimeError('a stale copy replaced the final text')
        results.append({'from': source.side, 'last_copy_ms': round(elapsed * 1000, 2),
                        'verified_during_motion': time.monotonic() <= end})
    return results


def run(args, work):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_CONFIG_HOME=str(work / 'config'),
               XDG_CACHE_HOME=str(work / 'cache'), XDG_STATE_HOME=str(work / 'state'),
               XDG_SESSION_TYPE='x11')
    binary = args.binary.resolve(strict=True)
    with ExitStack() as stack:
        def screen(geometry):
            server, name = launch(geometry=geometry)
            stack.callback(stop, server)
            connection = display.Display(name)
            stack.callback(connection.close)
            return name, connection

        def start(name, command, actor_env, *, stdin=subprocess.DEVNULL):
            log = stack.enter_context((work / name).open('wb'))
            actor = subprocess.Popen(command, env=actor_env, stdin=stdin, stdout=log, stderr=log)
            stack.callback(stop, actor)
            return actor

        def log(name):
            return (work / name).read_text(errors='replace')

        source, desktop = screen(f'{WIDTH}x{HEIGHT}x24')
        viewer, client = screen('1024x768x24')
        scene = Scene(desktop, args.rows)
        key = work / 'temp.key'
        subprocess.run([binary, 'keygen', '--output', key], env=env, check=True,
                       stdout=subprocess.DEVNULL, timeout=8)
        common = ['--key-file', key, '--stats-json']
        fixture = None
        if args.replace_file:
            fixture = work / 'fixture.bin'
            fixture.write_bytes(bytes(range(256)) * 8192)
            common.extend(['--clipboard-direction', 'both', '--clipboard-file-limit', '4M'])
        host = start('host', [binary, 'host', '--capture-source', 'root', '--once', '--listen',
                              '127.0.0.1:0', '--fps', str(FPS), *common,
                              *(['--allow-clipboard'] if args.bursts else [])],
                     env | {'DISPLAY': source})
        port = wait_for('listener', lambda: re.search(r'listening on 127\.0\.0\.1:(\d+)', log('host')), host)[1]
        proxy = start('proxy', [sys.executable, HERE / 'remote-fault-proxy.py',
                                '--upstream-host', '127.0.0.1', '--upstream-port', port,
                                '--pipelined', '--chunk-bytes', '4096',
                                '--c2s-latency-ms', str(args.rtt / 2), '--s2c-latency-ms', str(args.rtt / 2),
                                '--c2s-bytes-per-second', str(args.kbit * 125),
                                '--s2c-bytes-per-second', str(args.kbit * 125)], env)
        address = wait_for('proxy', lambda: log('proxy').strip(), proxy)
        target = '127.0.0.1:' + str(json.loads(address)['listening'][1])
        view = start('viewer', [binary, 'connect', target, '--view-only', '--jpeg',
                                '--window-size', f'{WIDTH}x{HEIGHT}', *common,
                                *(['--clipboard'] if args.bursts else [])], env | {'DISPLAY': viewer})
        actors = (host, view, proxy)

        def visible():
            for window in client.screen().root.query_tree().children:
                if window.get_attributes().map_state == X.IsViewable:
                    size = window.get_geometry()
                    if (size.width, size.height) == (WIDTH, HEIGHT) and sample(window) == 0:
                        return window

        try:
            window = wait_for('visible marker', visible, *actors)
            with ThreadPoolExecutor(max_workers=1) as pool:
                cancelled = threading.Event()
                started = time.monotonic()
                copies = None
                if args.bursts:
                    endpoints = [clipboard['Selection'](name, screen, env, start)
                                 for name, screen in [('remote', source), ('local', viewer)]]
                    begin = started + args.warmup
                    copies = pool.submit(copy_bursts, *endpoints, actors, begin, begin + args.seconds,
                                         args.bursts, cancelled, fixture)
                try:
                    result = measure(scene, window, started, args.warmup, args.seconds, actors, copies)
                    if copies is not None:
                        result['clipboard'] = copies.result()
                finally:
                    cancelled.set()
            # Let the last presentation ACK drain before the viewer closes.
            # Socket shutdown and this grace period are outside the sample.
            time.sleep(args.rtt / 1000 + .05)
            window.send_event(protocol.event.ClientMessage(
                window=window, client_type=client.intern_atom('WM_PROTOCOLS'),
                data=(32, [client.intern_atom('WM_DELETE_WINDOW'), 0, 0, 0, 0])))
            client.sync()
            if view.wait(timeout=15) or host.wait(timeout=15):
                raise RuntimeError('remote session did not close cleanly')
            result['quality_changes'] = [int(q) for q in re.findall(
                r'adaptive JPEG quality [^ ]+ [0-9]+ -> ([0-9]+)', log('host'))]
            if args.telemetry:
                args.telemetry.write_text(''.join(s + '\n' for s in log('host').splitlines()
                                                  if s.startswith('{')))
            return result
        except Exception:
            for name in ('host', 'viewer', 'proxy'):
                print(name, log(name)[-1200:], file=sys.stderr)
            raise


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--rtt', type=int, default=120, help='round-trip propagation delay in ms')
    parser.add_argument('--kbit', type=int, default=2000, help='per-direction limit in kbit/s')
    parser.add_argument('--rows', type=int, default=144, help='height of scrolling region')
    parser.add_argument('--warmup', type=int, default=3)
    parser.add_argument('--seconds', type=int, default=10)
    parser.add_argument('--bursts', type=int, default=0, help='alternating bursts of six UTF-8 copies')
    parser.add_argument('--replace-file', action='store_true',
                        help='copy a 2 MiB file 50 ms before each text burst')
    parser.add_argument('--telemetry', type=Path, help='optional host JSON-lines output')
    args = parser.parse_args()
    if not (0 <= args.rtt <= 2000 and args.kbit >= 1 and 32 <= args.rows <= HEIGHT
            and 0 <= args.warmup <= 300 and 1 <= args.seconds <= 1200 and 0 <= args.bursts <= 50):
        parser.error('invalid test parameters')
    if args.replace_file and not args.bursts:
        parser.error('--replace-file requires --bursts')
    with tempfile.TemporaryDirectory(prefix='jwm-link-') as temp:
        result = run(args, Path(temp).resolve())
    print(json.dumps(dict(result, rtt_ms=args.rtt, kbit=args.kbit, rows=args.rows,
                          seconds=args.seconds, warmup=args.warmup, replace_file=args.replace_file)))
