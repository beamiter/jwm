#!/usr/bin/env python3
"""Exercise remote sound on private PipeWire/Pulse sinks. No real desktop or microphone.

Needs Xvfb, unshare, dbus-run-session, PipeWire with WirePlumber, Pulse utilities
and ffmpeg. Add --phone for the Playwright browser test on the same test tone.
"""
import argparse
import array
from contextlib import ExitStack
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).parent.resolve()
helpers = runpy.run_path(str(HERE / 'test-remote-managed-clipboard.py'))
launch = runpy.run_path(str(HERE / 'test-remote-viewer-e2e.py'))['launch']
stop, wait_for = helpers['stop'], helpers['wait_for']


def exercise(args, work):
    if (os.environ.get('PULSE_SERVER') != f'unix:{work}/pulse/native'
            or os.environ.get('XDG_RUNTIME_DIR') != str(work)
            or os.getpid() > 10 or (work / 'pulse/native').exists()):
        raise RuntimeError('This test requires a fresh private PID namespace and audio server.')
    # Even a direct invocation of this helper must never configure host lo.
    os.unshare(os.CLONE_NEWNET)
    subprocess.run(['ip', 'link', 'set', 'lo', 'up'], check=True)
    env = os.environ.copy()
    binary = args.binary
    with ExitStack() as stack:
        def spawn(name, *argv, stdout=None, stdin=None, **extra):
            log = stack.enter_context((work / name).open('wb'))
            process = subprocess.Popen(argv, env=env | extra, stdout=stdout or log, stderr=log,
                                       stdin=stdin or subprocess.DEVNULL)
            stack.callback(stop, process)
            return process

        def log(name):
            return (work / name).read_text(errors='replace')

        def pactl(*cmd):
            return subprocess.check_output(['pactl', *cmd], text=True, timeout=5).strip()

        pipe = spawn('pipewire.log', 'pipewire')
        pulse = spawn('pulse.log', 'pipewire-pulse')
        policy = spawn('wp.log', 'wireplumber')
        wait_for('isolated Pulse server', lambda: not subprocess.run(
            ['pactl', 'info'], capture_output=True, timeout=2).returncode, pipe, pulse, policy)
        for sink in ('jwm-received', 'jwm-private'):
            pactl('load-module', 'module-null-sink', f'sink_name={sink}')
            wait_for('private audio device', lambda: sink in pactl('list', 'short', 'sinks'), policy, pipe)
        wait_for('audio policy', lambda: bool(pactl('get-default-sink')), policy)
        # A newly published node may not yet be selectable by WirePlumber.
        wait_for('private audio policy', lambda: not subprocess.run(
            ['pactl', 'set-default-sink', 'jwm-private'], capture_output=True, timeout=2).returncode,
            pipe, pulse, policy)
        wait_for('private monitor', lambda: pactl('get-default-sink') == 'jwm-private', policy)
        source_x, source = launch()
        viewer_x, display = launch()
        stack.callback(stop, source_x)
        stack.callback(stop, viewer_x)
        tone = spawn('frequency', 'ffmpeg', '-loglevel', 'error', '-f', 'lavfi', '-i',
                     'sine=frequency=880:duration=90', '-ar', '24000', '-ac', '1', '-f', 's16le', '-',
                     stdout=subprocess.PIPE)
        spawn('generator', 'paplay', '--device=jwm-private', '--rate=24000', '--channels=1',
              '--format=s16le', '--raw', stdin=tone.stdout)
        key = work / 'desk.key'
        subprocess.run([binary, 'keygen', '--output', key], check=True, capture_output=True)
        for test, (allow, request) in enumerate([(False, True), (True, False), (True, True)]):
            host_name, client_name = f'host{test}', f'client{test}'
            host = spawn(host_name, binary, 'host', '--display', source, '--listen', '127.0.0.1:0',
                         '--key-file', key, '--once', '--capture-source', 'root',
                         *(['--allow-audio'] if allow else []))
            address = wait_for('host listener', lambda: re.search(r'listening on (127\.0\.0\.1:\d+)',
                               log(host_name)), host, source_x)[1]
            viewer = [binary, 'connect', address, '--key-file', key, '--display', display,
                      '--toggle', '--view-only', '--jpeg', *(['--audio'] if request else [])]
            client = spawn(client_name, *viewer, PULSE_SINK='jwm-received')
            try:
                wait_for('viewer display', lambda: 'connected; view-only' in log(client_name),
                         host, client, source_x, viewer_x)
            except RuntimeError as error:
                raise RuntimeError(f"Sound scenario {test} failed\n{log(host_name)}\n{log(client_name)}") from error
            if allow and request:
                wait_for('sound after frame confirmation', lambda: 'sending desktop sound' in log(host_name),
                         host, client, tone)
                # Check the actual capture route before starting the independent
                # playback verifier. Some servers map @DEFAULT_MONITOR@ to the
                # first sink (the silent receiver) even after a default change.
                monitors = [row.split()[0] for row in pactl('list', 'short', 'sources').splitlines()
                            if row.split()[1] == 'jwm-private.monitor']
                capture = [row.split()[1] for row in pactl('list', 'short', 'source-outputs').splitlines()]
                assert len(monitors) == 1 and capture == monitors, (monitors, capture)
                data = work / 'received.pcm'
                with data.open('wb') as pcm:
                    record = spawn('record', 'parec', '--device=jwm-received.monitor', '--rate=24000',
                                   '--channels=1', '--format=s16le', '--raw', '--latency-msec=45', stdout=pcm)
                    wait_for('virtual viewer output', lambda: data.stat().st_size >= 96000, record, host, client)
                    stop(record)
                samples = array.array('h', data.read_bytes())
                # A full non-silent half second must contain about 440 rising crossings.
                crossings = max(sum(a < 0 <= b for a, b in zip(samples[i:i+12000], samples[i+1:i+12001]))
                                for i in range(0, len(samples)-12000, 3000))
                assert max(samples) > 500 and 365 <= crossings <= 500, (max(samples), crossings, log(client_name))
                print('System sound reached the viewer sink.', crossings, 'rising crossings in 500 ms.')
            else:
                time.sleep(.6)
                assert 'sending desktop sound' not in log(host_name)
                assert not pactl('list', 'short', 'source-outputs'), 'capture without mutual consent'
            subprocess.run(viewer, capture_output=True, timeout=5, check=True)
            assert client.wait(timeout=8) == 0 and host.wait(timeout=8) == 0
            wait_for('monitor stopped', lambda: not pactl('list', 'short', 'source-outputs'), pipe)
        print('One-sided sound requests stayed silent. Disconnect stopped capture.')
        if args.phone:
            subprocess.run([sys.executable, '-B', HERE / 'test-remote-phone-extras.py',
                            binary, '--test-tone'], check=True, timeout=50)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--phone', action='store_true')
    parser.add_argument('--isolated', type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if args.isolated:
        exercise(args, args.isolated)
        return
    with tempfile.TemporaryDirectory(prefix='jwm-test-sound-') as name:
        env = {key: value for key, value in os.environ.items()
               if key in ('PATH', 'PYTHONPATH', 'CHROMIUM_PATH', 'LANG', 'LD_LIBRARY_PATH')}
        env.update(HOME=name, XDG_RUNTIME_DIR=name, PULSE_SERVER='unix:' + name + '/pulse/native',
                   XDG_CONFIG_HOME=name + '/config', XDG_CACHE_HOME=name + '/cache',
                   XDG_STATE_HOME=name + '/state', XDG_SESSION_TYPE='x11',
                   GIO_USE_VFS='local', GTK_USE_PORTAL='0')
        subprocess.run(['unshare', '--user', '--map-root-user', '--pid', '--fork', '--mount-proc', '--net',
                        'dbus-run-session', '--', sys.executable, '-B', Path(__file__).resolve(), args.binary,
                        '--isolated', name, *(['--phone'] if args.phone else [])], check=True, env=env, timeout=100)


if __name__ == '__main__':
    main()
