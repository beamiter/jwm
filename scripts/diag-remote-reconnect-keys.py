#!/usr/bin/env python3
"""Exercise the native connection hub against a private relay and two owned Xvfb servers."""
import argparse
import json
import os
import re
import runpy
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from Xlib import X, display as xdisplay, protocol

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-relay.py')))
launch, stop, wait_for = (helpers[key] for key in ('launch', 'stop', 'wait_for'))


def run(binary, work, jwm, with_button):
    env = {k: v for k, v in os.environ.items()
           if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'WAYLAND_SOCKET')
           and not k.startswith('JWM_REMOTE_')}
    env.update(HOME=str(work), XDG_RUNTIME_DIR=str(work), XDG_STATE_HOME=str(work / 'state'),
               XDG_CACHE_HOME=str(work / 'cache'), XDG_CONFIG_HOME=str(work / 'config'))
    with ExitStack() as stack:
        source_x, source = launch()
        stack.callback(stop, source_x)
        viewer_x, env['DISPLAY'] = launch()
        stack.callback(stop, viewer_x)
        screen = xdisplay.Display(env['DISPLAY'])
        stack.callback(screen.close)
        desktop = xdisplay.Display(source)
        stack.callback(desktop.close)
        root = desktop.screen().root
        root.change_attributes(background_pixel=0x2468bc)
        root.clear_area()
        desktop.sync()

        def cmd(*args):
            return subprocess.run(args, env=env, capture_output=True, check=True,
                                  text=True, timeout=15).stdout.strip()

        def send(*args):
            return cmd('xdotool', *args)

        def start(name, *args, on=env['DISPLAY']):
            log_file = stack.enter_context((work / name).open('wb'))
            process = subprocess.Popen([binary, *args], env=env | {'DISPLAY': on},
                                       stdin=subprocess.DEVNULL, stderr=log_file)
            stack.callback(stop, process)
            return process

        def log(name):
            return (work / name).read_text(errors='replace')

        def close_viewer():
            def visible():
                try:
                    return send('search', '--onlyvisible', '--name', 'JWM Remote')
                except subprocess.CalledProcessError:
                    return None
            win = wait_for('visible viewer', visible, picker)
            viewer = screen.create_resource_object('window', int(win))
            viewer.send_event(protocol.event.ClientMessage(
                window=viewer, client_type=screen.intern_atom('WM_PROTOCOLS'),
                data=(32, [screen.intern_atom('WM_DELETE_WINDOW'), 0, 0, 0, 0])))
            screen.sync()
            assert picker.wait(timeout=12) == 0

        config = work / 'config/jwm'
        if jwm:
            cmd(jwm, '--gen-config')
            template = config / 'config_x11.toml'
            template.write_text(re.sub(r'^ui_theme = ".*"$', 'ui_theme = "glass-dark"',
                                       template.read_text(), count=1, flags=re.MULTILINE))

        keys = config / 'remote'
        keys.mkdir(mode=0o700, parents=True)
        (keys / 'hosts').mkdir(mode=0o700)
        desk, access = keys / 'hosts/Desk.key', keys / 'relay.key'
        for path in (desk, access, keys / 'hosts/Laptop.key'):
            cmd(binary, 'keygen', '--output', path)
        relay = start('relay', 'relay', '--listen', '127.0.0.1:0', '--relay-key-file', access)
        endpoint = wait_for('listener', lambda: re.search(r'relay listening on (\S+)', log('relay')), relay)[1]
        setup = keys / 'relay.toml'
        setup.write_text(f'address = "{endpoint}"\n')
        setup.chmod(0o600)
        route = ['--relay', f'Desk@{endpoint}', '--key-file', desk, '--relay-key-file', access]
        host = start('host', 'host', '--capture-source', 'root', '--allow-input',
                     '--allow-clipboard', '--fixed-jpeg-quality', *route, on=source)
        wait_for('registration', lambda: 'registered at relay' in log('host'), host)
        cmd(binary, 'profile', 'init')
        cmd(binary, 'profile', 'save', 'studio', '--', 'connect', '--grab-input', '--clipboard', *route)
        picker = start('control', 'connect', '--grab-input', '--clipboard',
                       '--window-size', '640x400', '--jpeg', *route)
        wait_for('normal control ready', lambda: 'connected; keyboard + pointer; clipboard ' in log('control'),
                 picker, host)
        assert 'clipboard off' not in log('control')
        viewer = send('search', '--onlyvisible', '--name', 'JWM Remote').splitlines()
        assert len(viewer) == 1, viewer
        viewer=viewer[0]
        surface = screen.create_resource_object('window', int(viewer))
        def painted():
            pixel = surface.get_image(160, 120, 1, 1, X.ZPixmap, 0xffffff).data
            order = 'little' if screen.display.info.image_byte_order == X.LSBFirst else 'big'
            rgb = int.from_bytes(pixel, order)
            return all(abs((rgb >> n & 255) - (0x2468bc >> n & 255)) <= 12 for n in (0, 8, 16))

        wait_for('first host-derived viewer pixel', painted, picker, host)
        start_point = root.query_pointer()
        send('windowfocus', '--sync', viewer, 'mousemove', '--window', viewer, '320', '200',
             'click', '1', 'mousemove', '--window', viewer, '100', '100')
        assert send('getwindowfocus','-f') == viewer
        def near_host_point():
            point = root.query_pointer()
            geom = root.get_geometry()
            x,y = round(100*geom.width/640), round(100*geom.height/400)
            if abs(point.root_x-x)<=3 and abs(point.root_y-y)<=3:
                return [point.root_x,point.root_y]

        changed = wait_for('verified host pointer motion', lambda: near_host_point(), picker, host)
        print(json.dumps(dict(receipt='synthetic-presentation-and-pointer-ready',
                              original=[start_point.root_x,start_point.root_y],actual=changed,
                              held_arm=with_button)),flush=True)

        def positions(x):
            keymap = x.query_keymap()
            return [code for code in (38,50) if keymap[code // 8] & (1 << (code % 8))]

        assert positions(desktop) == [] and positions(screen) == []
        rows = []
        def state(name, keys):
            latest = None
            deadline = time.monotonic() + 1.8
            while time.monotonic() < deadline:
                latest = positions(desktop)
                if latest == keys:
                    break
                time.sleep(.04)
            assert picker.poll() is None and host.poll() is None, "owned process ended"
            rows.append(dict(phase=name, viewer=positions(screen),host=latest,expected=keys,
                             focus=send('getwindowfocus','-f') == viewer))
            return latest == keys

        try:
            if with_button:
                send('mousedown','1')
                wait_for('host pointer button held', lambda: root.query_pointer().mask & X.Button1Mask,
                         picker, host)
            send('keydown','a')
            letter=state('plain',[38])
            send('keyup','a')
            assert state('plain-released',[])
            send('keydown','Shift_L')
            single=state('shift',[50])
            send('keydown','a')
            combo=state('combo',[38,50])
        finally:
            send('keyup','a','keyup','Shift_L','mouseup','1')
            wait_for('host pointer released', lambda: not root.query_pointer().mask & X.Button1Mask,
                     picker, host)
            neutral=state('released',[])
        assert all(row['viewer'] == row['expected'] for row in rows), rows
        assert neutral, rows
        assert all(row['focus'] for row in rows), rows
        close_viewer()
        print(json.dumps(dict(held_arm=with_button, plain_delivered=letter,
                              shift_delivered=single,combo_delivered=combo,
                              neutral=neutral,states=rows)),flush=True)
        return letter and single and combo

if __name__ == '__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary',type=Path)
    parser.add_argument('--jwm',type=Path,required=True)
    args=parser.parse_args()
    results=[]
    for with_button in (False,True,True,False):
        with tempfile.TemporaryDirectory(prefix="jwm-remote-ready-keys-") as name:
            ok=run(args.binary.resolve(),Path(name),args.jwm.resolve(),with_button)
            results.append(dict(held_arm=with_button,delivered=ok))
    print(json.dumps(dict(receipt="ready-input-with-and-without-held-button",results=results)),flush=True)
    assert all(row['delivered'] for row in results), "an approved input path did not deliver keys"
