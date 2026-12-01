#!/usr/bin/env python3
"""Launch both shipping GIO desktop entries with a real bridge player and mpv.

Each mode gets a new private D-Bus and Xvfb. Only synthetic fixtures are read.
The decoder wrapper records options and disables sound, then execs real mpv.
"""
import argparse
import ast
import ctypes as c
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
NAME = 'org.mpris.MediaPlayer2.jwm'
OBJECT = '/org/mpris/MediaPlayer2'
PLAYER = 'org.mpris.MediaPlayer2.Player'


def wait(description, probe, timeout=12):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        last = probe()
        if last:
            return last
        time.sleep(.05)
    raise RuntimeError(f'Timed out waiting for {description}: {last!r}')


def gdbus(env, method, *args, destination=NAME, object_path=OBJECT):
    result = subprocess.run(['gdbus', 'call', '--session', '--timeout', '2',
                             '--dest', destination, '--object-path', object_path,
                             '--method', method, *args], env=env, text=True,
                            capture_output=True, timeout=4)
    if result.returncode:
        return ''
    return result.stdout


def property_get(env, interface, name):
    return gdbus(env, 'org.freedesktop.DBus.Properties.Get', interface, name)


def playback_position(env):
    match = re.search(r'<(?:int64 )?(\d+)>', property_get(env, PLAYER, 'Position'))
    return int(match[1]) if match else 0


def unique_owner(env):
    result = gdbus(env, 'org.freedesktop.DBus.GetNameOwner', NAME,
                   destination='org.freedesktop.DBus', object_path='/org/freedesktop/DBus')
    return ast.literal_eval(result.strip())[0] if result else None


def exact_queue(env):
    # gdbus prints one variant wrapping the array: (<['file:///...']>,).
    # Fixtures use ASCII URIs, including percent-escaped spaces.
    result = property_get(env, 'org.jwm.Player', 'QueuedUrls').strip()
    if result == '(<@as []>,)':
        return []
    if result.startswith('(<[') and result.endswith(']>,)'):
        return ast.literal_eval(result[2:-3])
    return None


def player_window(env):
    search = subprocess.run(['xdotool', 'search', '--onlyvisible', '--classname', '^jwm-player$'],
                            env=env, text=True, capture_output=True, timeout=3)
    ids = search.stdout.splitlines()
    if search.returncode or len(ids) != 1 or not ids[0].isdecimal():
        return None
    window = ids[0]
    pid = subprocess.check_output(['xdotool', 'getwindowpid', window],
                                  env=env, text=True, timeout=3).strip()
    stats = subprocess.check_output(['xwininfo', '-id', window],
                                    env=env, text=True, timeout=3)
    geometry = re.findall(r'^  (?:Width|Height): (\d+)$', stats, re.MULTILINE)
    if not pid.isdecimal() or len(geometry) != 2:
        return None
    return int(window), int(pid), *map(int, geometry)


def center_pixels(env, surface):
    # Read the actual X11 backing pixels of the private 24-bit window.
    # XGetImage excludes the hardware pointer and avoids ffmpeg's RGB path.
    window, _, width, height = surface
    args = {
        'XOpenDisplay': ([c.c_char_p], c.c_void_p),
        'XCloseDisplay': ([c.c_void_p], c.c_int),
        'XGetImage': ([c.c_void_p, c.c_ulong, c.c_int, c.c_int, c.c_uint, c.c_uint,
                       c.c_ulong, c.c_int], c.c_void_p),
        'XGetPixel': ([c.c_void_p, c.c_int, c.c_int], c.c_ulong),
        'XDestroyImage': ([c.c_void_p], c.c_int),
    }
    x11 = c.CDLL('libX11.so.6')
    for name, (inputs, result) in args.items():
        call = getattr(x11, name)
        call.argtypes, call.restype = inputs, result
    display = x11.XOpenDisplay(os.fsencode(env['DISPLAY']))
    if not display:
        raise RuntimeError('cannot read the private Xvfb display')
    try:
        image = x11.XGetImage(display, window, (width - 2) // 2, (height - 2) // 2,
                              2, 2, c.c_ulong(-1).value, 2)
        if not image:
            raise RuntimeError('XGetImage cannot read the player window')
        try:
            pixels = [x11.XGetPixel(image, x, y) for y in range(2) for x in range(2)]
            return tuple(tuple((rgb >> shift) & 255 for shift in (16, 8, 0)) for rgb in pixels)
        finally:
            x11.XDestroyImage(image)
    finally:
        x11.XCloseDisplay(display)


def check_warm_video(env, work, logfile):
    before_owner = wait('unique Music service owner', lambda: unique_owner(env))
    before_surface = wait('mapped X11 Music surface', lambda: player_window(env))
    clip = work / 'clip one.mp4'
    desktop = ROOT / 'bridge/dist/jwm-video.desktop'
    with logfile.open('a') as log:
        subprocess.run(['gio', 'launch', str(desktop), str(clip)], env=env,
                       stdout=log, stderr=log, timeout=5, check=True)
    wait('ordinary Video launch replaces Music queue exactly',
         lambda: exact_queue(env) == [clip.as_uri()])
    wait('now-playing clip metadata',
         lambda: clip.as_uri() in property_get(env, PLAYER, 'Metadata'))
    wait('seekable video in the same decoder',
         lambda: '<true>' in property_get(env, PLAYER, 'CanSeek'))
    assert unique_owner(env) == before_owner, 'warm launch replaced the Music player D-Bus owner'
    after_surface = wait('mapped X11 Video surface', lambda: player_window(env))
    assert after_surface == before_surface, (before_surface, after_surface)
    last = ()

    def movie_pixels():
        nonlocal last
        last = center_pixels(env, after_surface)
        return all(abs(sample - expected) <= 16 for pixel in last
                   for sample, expected in zip(pixel, (31, 154, 90)))

    try:
        wait('unique video pixels in the reused decoder window', movie_pixels)
    except RuntimeError as error:
        raise RuntimeError(f'{error}; surface={after_surface}; center RGB={last}') from error
    print(f'Music to Video: same native window, decoder and geometry; clip RGB {last[0]}')


def check_desktop(binary, work, mode, real_mpv):
    sandbox = work / mode
    sandbox.mkdir()
    for child in ['bin', 'config', 'data', 'cache', 'state', 'runtime']:
        (sandbox / child).mkdir(mode=0o700)
    bindir = sandbox / 'bin'
    (bindir / 'jwm-player').symlink_to(binary)
    wrapper = bindir / 'mpv'
    wrapper.write_text(
        f'#!{sys.executable}\n'
        'import json, os, sys\n'
        'from pathlib import Path\n'
        'log = Path(os.environ["JWM_TEST_DECODER_ARGV"])\n'
        'pending = log.with_suffix(".partial")\n'
        'pending.write_text(json.dumps(sys.argv[1:]))\n'
        'pending.replace(log)\n'
        'target = os.environ["JWM_TEST_REAL_MPV"]\n'
        'os.execv(target, [target, "--ao=null", "--vo=x11", *sys.argv[1:]])\n'
    )
    wrapper.chmod(0o700)
    argv_log = sandbox / 'decoder.json'
    env = os.environ.copy()
    env.update(PATH=str(bindir) + os.pathsep + env['PATH'],
               HOME=str(sandbox), XDG_CONFIG_HOME=str(sandbox / 'config'),
               XDG_DATA_HOME=str(sandbox / 'data'), XDG_CACHE_HOME=str(sandbox / 'cache'),
               XDG_STATE_HOME=str(sandbox / 'state'), XDG_RUNTIME_DIR=str(sandbox / 'runtime'),
               GIO_USE_VFS="local",
               JWM_TEST_DECODER_ARGV=str(argv_log), JWM_TEST_REAL_MPV=real_mpv)
    env.pop('JWM_EVA_MEDIA_REQUEST', None)
    env.pop('WAYLAND_DISPLAY', None)
    env.pop('PULSE_SERVER', None)
    env.pop('PIPEWIRE_REMOTE', None)
    env.pop('JWM_SOCKET', None)
    if mode == 'music':
        desktop = ROOT / 'bridge/dist/jwm-player.desktop'
        files = [work / 'track one.wav', work / 'track two.wav']
        option = '--geometry=560x420'
    else:
        desktop = ROOT / 'bridge/dist/jwm-video.desktop'
        files = [work / 'clip one.mp4']
        option = '--autofit=80%x80%'
    output = sandbox / 'launcher.log'
    try:
        with output.open('w') as log:
            subprocess.run(['gio', 'launch', str(desktop), *(str(f) for f in files)],
                           env=env, stdout=log, stderr=log, timeout=5, check=True)
        argv = wait('real decoder launch', lambda: json.loads(argv_log.read_text())
                    if argv_log.is_file() else None)
        assert option in argv, (mode, argv)
        assert not ({'--geometry=560x420', '--autofit=80%x80%'} - {option}) & set(argv)
        expected = [f.as_uri() for f in files]

        def queue():
            seen = property_get(env, 'org.jwm.Player', 'QueuedUrls')
            positions = [seen.find(uri) for uri in expected]
            return positions[0] >= 0 and positions == sorted(set(positions))

        wait('ordered queue from the real desktop entry', queue)
        wait('decoded and seekable local media',
             lambda: '<true>' in property_get(env, PLAYER, 'CanSeek'))
        wait('first file in real MPRIS metadata',
             lambda: expected[0] in property_get(env, PLAYER, 'Metadata'))
        if mode == 'music':
            assert gdbus(env, f'{PLAYER}.Next')
            wait('second track after MPRIS Next',
                 lambda: expected[1] in property_get(env, PLAYER, 'Metadata'))
            assert queue(), 'Next unexpectedly changed queue order'
            check_warm_video(env, work, output)
        else:
            previous_owner = unique_owner(env)
            surface = wait('mapped Video window', lambda: player_window(env))
            assert gdbus(env, f'{PLAYER}.Seek', '8000000')
            wait('8-second seek on the first launch', lambda: playback_position(env) > 7000000)
            subprocess.run(['xdotool', 'windowfocus', str(surface[0]), 'key', 'q'],
                           env=env, check=True, timeout=3)
            wait('native quit releases the player bus name', lambda: unique_owner(env) is None)
            with output.open('a') as log:
                subprocess.run(['gio', 'launch', str(desktop), str(files[0])], env=env,
                               stdout=log, stderr=log, timeout=5, check=True)
            new_owner = wait('reopened Video desktop entry', lambda: unique_owner(env))
            assert new_owner != previous_owner
            wait('resume after native quit', lambda: playback_position(env) > 7000000, timeout=4)
            print('Video desktop entry: native quit and relaunch restored its playback position')
        print(f'{desktop.name}: actual {mode} route, decoded synthetic media, queue verified')
    except Exception:
        if output.is_file():
            print(output.read_text(), file=sys.stderr)
        raise
    finally:
        gdbus(env, 'org.mpris.MediaPlayer2.Quit')


def make_media(work):
    ffmpeg = ['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i']
    for source, name, opts in [
        ('sine=frequency=440:duration=30', 'track one.wav', ['-c:a', 'pcm_s16le']),
        ('sine=frequency=880:duration=30', 'track two.wav', ['-c:a', 'pcm_s16le']),
        ('color=c=0x1f9a5a:s=320x180:r=15:d=30', 'clip one.mp4', ['-c:v', 'mpeg4']),
    ]:
        subprocess.run([*ffmpeg, source, *opts, str(work / name)], timeout=10, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('player', type=Path)
    parser.add_argument('--child', nargs=3, metavar=('WORK', 'MODE', 'MPV'))
    args = parser.parse_args()
    binary = args.player.resolve(strict=True)
    if args.child:
        work, mode, mpv = args.child
        if mode not in ('music', 'video') or os.environ.get('JWM_ENTRY_TEST_BUS') != 'owned':
            parser.error('the dispatcher must provide a fresh private session')
        check_desktop(binary, Path(work), mode, mpv)
        return
    mpv = shutil.which('mpv')
    if not mpv:
        parser.error('mpv is required')
    with tempfile.TemporaryDirectory(prefix='jwm-player-entry-proof-') as temporary:
        work = Path(temporary)
        make_media(work)
        env = os.environ.copy()
        for key in ('DBUS_SESSION_BUS_ADDRESS', 'DBUS_SESSION_BUS_PID', 'DISPLAY',
                    'WAYLAND_DISPLAY', 'XAUTHORITY', 'DBUS_STARTER_ADDRESS', 'DBUS_STARTER_BUS_TYPE'):
            env.pop(key, None)
        env['JWM_ENTRY_TEST_BUS'] = 'owned'
        for mode in ('music', 'video'):
            subprocess.run(
                ['dbus-run-session', '--', 'xvfb-run', '-a', '-s',
                 '-screen 0 1280x800x24 -nolisten tcp', sys.executable,
                 str(Path(__file__).resolve()), str(binary), '--child', str(work), mode, mpv],
                env=env, timeout=40, check=True)


if __name__ == '__main__':
    main()
