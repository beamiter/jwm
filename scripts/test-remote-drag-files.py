#!/usr/bin/env python3
"""Drag files across the X11 viewer in both directions on two owned Xvfb displays.

Requires GTK 3 (PyGObject), python-xlib, xclip and xdotool. Only the viewer display
receives test input. Both file sources and destinations run GTK's native XDND.
"""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
from urllib.parse import unquote, urlsplit

from Xlib import X, display as xdisplay, protocol

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-relay.py')))
launch, stop, wait_for, require = (helpers[k] for k in ('launch', 'stop', 'wait_for', 'require'))


def fixture(work):
    """A GTK window with a selectable source above a drop destination."""
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    gi.require_version('GdkX11', '3.0')
    from gi.repository import Gdk, GdkX11, GLib, Gtk

    window = Gtk.Window()
    window.set_decorated(False)
    x, y = (128, 80) if work.name == 'host' else (880, 144)
    window.move(x, y)
    window.set_default_size(240, 320)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, homogeneous=True)
    window.add(box)
    source, target = Gtk.EventBox(), Gtk.EventBox()
    for widget, label in ((source, 'Files'), (target, 'Drop here')):
        widget.add(Gtk.Label(label=label))
        box.add(widget)

    def record(event, **fields):
        print(json.dumps({'event': event, **fields}), flush=True)

    def select(*_):
        record('selected')
        source.get_child().set_text('Selected')
        source.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, types, actions)

    feedback = None

    def begin(_, context):
        nonlocal feedback
        record('dragging')
        if work.name != 'local':
            return

        def watch_status():
            nonlocal feedback
            # Observe XdndStatus without requesting any URI bytes.
            dest = context.get_dest_window()
            if dest is not None and context.get_selected_action() == Gdk.DragAction.COPY:
                feedback = None
                record('copy_ready', window=GdkX11.X11Window.get_xid(dest))
                return GLib.SOURCE_REMOVE
            return GLib.SOURCE_CONTINUE

        feedback = GLib.timeout_add(10, watch_status)

    def ended(*_):
        if feedback is not None:
            GLib.source_remove(feedback)
        record('ended')

    def offer(_, context, data, info, stamp):
        paths = sorted((work / 'originals').iterdir())
        record('offered', accepted=data.set_uris([path.as_uri() for path in paths]))

    def receive(_, context, x, y, data, info, stamp):
        record('received', copy=context.get_selected_action() == Gdk.DragAction.COPY,
               uris=data.get_uris())

    types = [Gtk.TargetEntry.new('text/uri-list', 0, 1)]
    actions = Gdk.DragAction.COPY | Gdk.DragAction.MOVE
    source.add_events(Gdk.EventMask.BUTTON_RELEASE_MASK)
    source.connect('button-release-event', select)
    source.connect('drag-begin', begin)
    source.connect('drag-data-get', offer)
    source.connect('drag-data-delete', lambda *_: record('deleted'))
    source.connect('drag-end', ended)
    target.drag_dest_set(Gtk.DestDefaults.ALL, types, actions)
    target.connect('drag-data-received', receive)
    window.show_all()
    record('ready')
    Gtk.main()


def run(binary, work, direction, seamless):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'XAUTHORITY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(GDK_BACKEND='x11', NO_AT_BRIDGE='1',
               XDG_RUNTIME_DIR=str(work), HOME=str(work))
    with ExitStack() as stack:
        actors = []

        def start(name, side, *args):
            output = stack.enter_context((work / f'{name}.log').open('wb'))
            child = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=output,
                                     stderr=subprocess.STDOUT, env=side)
            stack.callback(stop, child)
            actors.append(child)
            return child

        def log(name):
            return (work / f'{name}.log').read_text(errors='replace')

        def events(side, event):
            return [row for line in log(f'gtk-{side}').splitlines(keepends=True)
                    if line.startswith('{') and line.endswith('\n')
                    and (row := json.loads(line))['event'] == event]

        def desktop(side, geometry):
            server, display = launch(geometry=geometry)
            stack.callback(stop, server)
            folder = work / side
            originals = folder / 'originals'
            (originals / '目录').mkdir(parents=True)
            (originals / 'a # %.bin').write_bytes(side.encode() + bytes(range(256)) * 1024)
            (originals / '目录' / 'nested.txt').write_text(side + ' — 测试')
            cache = folder / 'cache'
            cache.mkdir(mode=0o700)
            side_env = env | {'DISPLAY': display, 'XDG_CACHE_HOME': str(cache)}
            start(f'gtk-{side}', side_env, sys.executable, '-B', __file__, '--fixture', folder)
            wait_for(f'{side} GTK', lambda: events(side, 'ready'), *actors)
            return side_env

        host = desktop('host', '800x600x24')
        local = desktop('local', '1280x800x24')
        screen = xdisplay.Display(local['DISPLAY'])
        stack.callback(screen.close)
        screen.xfixes_query_version()

        def send(*args):
            return subprocess.run(['xdotool', *map(str, args)], env=local, text=True, timeout=8,
                                  check=True, capture_output=True).stdout.strip()

        key = work / 'session.key'
        subprocess.run([binary, 'keygen', '--output', key], env=env, timeout=10,
                       check=True, stdout=subprocess.DEVNULL)
        server = start('host', host, binary, 'host', '--capture-source', 'root', '--once',
                       '--allow-input', '--allow-clipboard', '--clipboard-direction', direction,
                       '--listen', '127.0.0.1:0', '--key-file', key)
        endpoint = wait_for('loopback listener', lambda: re.search(
            r'listening on (127\.0\.0\.1:\d+)', log('host')), *actors)[1]
        grab = ['--grab-input', f'--seamless-input={seamless}'] if seamless else []
        viewer = start('viewer', local, binary, 'connect', endpoint, '--key-file', key, '--clipboard',
                       '--escape-key', 'Pause', '--window-size', '640x480', '--window-position', '32,64',
                       '--jpeg', *grab)
        wait_for('connected viewer', lambda: 'connected;' in log('viewer'), *actors)
        win = send('search', '--onlyvisible', '--name', 'JWM Remote')
        send('windowfocus', '--sync', win)
        window = screen.create_resource_object('window', int(win))

        def aware():
            return window.get_full_property(screen.intern_atom('XdndAware'), X.AnyPropertyType)

        hint = {'both': 'both ways', 'to-host': 'to host', 'from-host': 'from host'}[direction]
        wait_for('negotiated drag direction',
                 lambda: 'drag files ' + hint in send('getwindowname', win), *actors)
        if direction != 'from-host':
            wait_for('viewer file drop target', aware, *actors)

        def drag(source, destination, start_x, start_y, end_x, end_y):
            send('mousemove', start_x, start_y, 'sleep', .10, 'click', 1)
            wait_for(f'{source} selection', lambda: events(source, 'selected'), *actors)
            require(not events(source, 'offered'), 'selection alone exported files')
            send('mousedown', 1, 'sleep', .05, 'mousemove', start_x + 40, start_y)
            wait_for(f'{source} native drag', lambda: events(source, 'dragging'), *actors)
            send('mousemove', start_x + 65, start_y, 'sleep', .08,
                 'mousemove', end_x - 15, end_y, 'sleep', .10,
                 'mousemove', end_x, end_y, 'sleep', .10)
            if source == 'local' and direction != 'from-host':
                wait_for('viewer XDND copy feedback',
                         lambda: any(row['window'] == int(win) for row in events(source, 'copy_ready')),
                         *actors)
            require(not events(source, 'offered'), 'hover alone exported files')
            if source == 'host' and direction != 'to-host':
                cursor = screen.xfixes_get_cursor_image(window)
                require(any(pixel >> 24 for pixel in cursor.cursor_image),
                        'pointer invisible while choosing local destination')
            send('mouseup', 1)
            wait_for(f'{source} source completion', lambda: events(source, 'ended'), *actors)
            require(not events(source, 'deleted'), 'source was asked to delete originals')
            if direction == ('to-host' if source == 'host' else 'from-host'):
                require(not events(source, 'offered') and not events(destination, 'received'),
                        'file drag exceeded host clipboard direction')
                return
            require(any(row['accepted'] for row in events(source, 'offered')), 'no URI conversion')
            received = wait_for(f'{destination} file drop', lambda: events(destination, 'received'),
                                *actors)
            require(len(received) == 1 and received[0]['copy'], 'expected a single copy drop')
            uris = [urlsplit(uri) for uri in received[0]['uris']]
            require(all(uri.scheme == 'file' and not uri.netloc for uri in uris), 'nonlocal URI')
            pasted = subprocess.check_output(
                ['xclip', '-selection', 'clipboard', '-t', 'text/uri-list', '-o'],
                env=host if destination == 'host' else local, text=True, timeout=5)
            require(pasted.splitlines() == received[0]['uris'], 'paste did not match drop')
            copied = [Path(unquote(uri.path)).resolve(strict=True) for uri in uris]
            originals = work / source / 'originals'
            stage = work / destination / 'cache/jwm/remote-clipboard'
            require(all(path.is_relative_to(stage) for path in copied), 'drop bypassed staging')
            require(sorted(path.name for path in copied) == ['a # %.bin', '目录'], 'wrong file list')
            for path in copied:
                relative = path.name if path.is_file() else Path(path.name) / 'nested.txt'
                require((path.parent / relative).read_bytes() == (originals / relative).read_bytes(),
                        'source changed or destination bytes differ')

        # Host 800x600 is viewed at 80%, offset by (32,64) on the local display.
        drag('local', 'host', 1000, 224, 230, 320)
        drag('host', 'local', 230, 192, 1000, 384)
        send('windowfocus', '--sync', win, 'key', 'ctrl+super+alt+Pause')
        wait_for('clipboard restriction', lambda: 'restriction confirmed' in log('viewer'), *actors)
        wait_for('drop target removal', lambda: aware() is None, *actors)
        require('drag files ' not in send('getwindowname', win), 'stale drag permission')
        window.send_event(protocol.event.ClientMessage(
            window=window, client_type=screen.intern_atom('WM_PROTOCOLS'),
            data=(32, [screen.intern_atom('WM_DELETE_WINDOW'), 0, 0, 0, 0])))
        screen.sync()
        require(viewer.wait(timeout=12) == server.wait(timeout=12) == 0, 'unclean shutdown')
        print(f'Native GTK file and folder drops, paste and revocation passed ({direction}).')


if __name__ == '__main__':
    if sys.argv[1:2] == ['--fixture']:
        fixture(Path(sys.argv[2]))
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument('binary', type=Path)
        directions = ('both', 'to-host', 'from-host')
        parser.add_argument('--direction', choices=directions, help='run only this host policy')
        parser.add_argument('--seamless-input', choices=('click', 'hover'), help='also grab local input')
        args = parser.parse_args()
        for direction in [args.direction] if args.direction else directions:
            with tempfile.TemporaryDirectory(prefix='jwm-drag-files-') as directory:
                try:
                    run(args.binary.resolve(strict=True), Path(directory), direction, args.seamless_input)
                except Exception:
                    for trace in Path(directory).glob('*.log'):
                        print(trace.name, trace.read_text(errors='replace')[-1500:])
                    raise
