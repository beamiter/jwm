#!/usr/bin/env python3
"""Launch both shipping GIO desktop entries with a real bridge player and mpv.

Each mode gets a new private D-Bus and Xvfb. Only synthetic fixtures are read.
The decoder wrapper records options and disables sound, then execs real mpv.
"""
import argparse
import ast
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


def clip_center_is_green(env, window):
    # Capture this actual movie window (not the entire screen). One 2×2
    # sample avoids relying on position, desktop background, or codecs' exact
    # RGB rounding. The fixture never contains a different green frame.
    run = subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'x11grab',
                          '-window_id', str(window), '-framerate', '10',
                          '-i', env['DISPLAY'], '-frames:v', '1',
                          '-vf', 'crop=2:2:(iw-2)/2:(ih-2)/2,format=rgb24',
                          '-f', 'rawvideo', '-'], env=env, capture_output=True, timeout=4)
    return run.returncode == 0 and len(run.stdout) == 12 and all(
        abs(sample - expected) <= 16
        for sample, expected in zip(run.stdout, [31, 154, 90] * 4)
    )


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
    wait('unique video pixels in the reused decoder window',
         lambda: clip_center_is_green(env, after_surface[0]))
    print('Music to Video: same native window, decoder and geometry; exact clip queue verified')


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
