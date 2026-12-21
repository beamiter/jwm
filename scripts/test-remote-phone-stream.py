#!/usr/bin/env python3
"""Measure decoded frames on an isolated Xvfb desktop through a private relay.

Requires python-xlib and Playwright Chromium. Set CHROMIUM_PATH for a local
browser. --min-fps is optional because CI machine speeds vary.
"""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import re
import runpy
import statistics
import subprocess
import sys
import tempfile

from playwright.sync_api import sync_playwright

helpers = runpy.run_path(str(Path(__file__).with_name('test-remote-phone.py')))
launch, stop, wait_for = (helpers[k] for k in ('launch', 'stop', 'wait_for'))

# Repaint at a higher frequency than the fastest negotiated tier. Moving
# rects and scrolling high-contrast text exercise cursor and damage tracking.
PAINT = """
from Xlib import display
import sys
import time
d = display.Display()
root = d.screen().root
gc = root.create_gc(foreground=0x143348)
w, h = d.screen().width_in_pixels, d.screen().height_in_pixels
root.fill_rectangle(gc, 0, 0, w, h)
gc.change(foreground=0xffddb4)
for y in range(18, h, 22):
    root.draw_text(gc, 28, y, 'JWM remote desktop   0123456789   ABCDEFG   ' * 4)
frame = 0
while True:
    for color, x in [(0x143348, (frame - 1) * 9), (0x4bd4bd, frame * 9)]:
        gc.change(foreground=color)
        root.fill_rectangle(gc, x % (w - 120), 20, 120, h - 40)
    gc.change(foreground=(frame * 2654435761) & 0xffffff)
    root.fill_rectangle(gc, w // 3, h // 3, w // 3, h // 3)
    if "dense" in sys.argv and frame % 3 == 0:
        # Unlike a moving rectangle, changing high-contrast text exercises
        # the encoder rate controller under constrained bandwidth.
        gc.change(foreground=0x143348)
        root.fill_rectangle(gc, 15, 15, w // 2, h - 30)
        gc.change(foreground=0xfedcaf)
        for y in range(38, h - 20, 20):
            root.draw_text(gc, 30, y, ('JWM public relay #%s %d Terminal ' % ((y+frame)*152176541, y+frame))*3)
    if "latency" in sys.argv:
        # Respond only to the actual X11 pointer, never to an input ACK.
        color = 0xff2020 if root.query_pointer().root_x >= w // 2 else 0x2020ff
        gc.change(foreground=color)
        root.fill_rectangle(gc, 4*w//5-48, 4*h//5-48, 96, 96)
    d.flush()
    frame += 1
    time.sleep(.009)
"""

def run(args, work):
    with ExitStack() as cleanup:
        host_prefix = []
        public = local = '127.0.0.1'
        if args.netns:
            # The relay/browser and computer use separate isolated LAN IPs.
            # No route, interface or qdisc is ever changed on the real host.
            previous = os.readlink('/proc/self/ns/net')
            os.unshare(os.CLONE_NEWNET)
            assert os.readlink('/proc/self/ns/net') != previous
            child = subprocess.Popen(['unshare', '--net', 'sh', '-ec', 'echo ready; exec cat'],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            cleanup.callback(stop, child)
            assert child.stdout.readline() == b'ready\n'
            host_prefix = ['nsenter', '-t', str(child.pid), '-n', '--']
            public, local = '10.82.3.1', '10.82.3.2'
            def execute(prefix, *cmd):
                subprocess.run([*prefix, *cmd], check=True, timeout=5)

            execute([], 'ip', 'link', 'add', 'viewer', 'type', 'veth', 'peer', 'name', 'desktop')
            execute([], 'ip', 'link', 'set', 'desktop', 'netns', str(child.pid))
            for prefix, interface, address in [([], 'viewer', public), (host_prefix, 'desktop', local)]:
                execute(prefix, 'ip', 'link', 'set', 'lo', 'up')
                execute(prefix, 'ip', 'address', 'add', address + '/24', 'dev', interface)
                execute(prefix, 'ip', 'link', 'set', interface, 'up')
            assert not subprocess.check_output(['ip', 'route', 'show', 'default'])

            def degrade(slow):
                for prefix, interface in (([], 'viewer'), (host_prefix, 'desktop')):
                    execute(prefix, 'tc', 'qdisc', 'replace', 'dev', interface, 'root', 'netem',
                            'delay', '250ms' if slow else '10ms')

        server, display = launch(geometry=args.geometry + 'x24')
        cleanup.callback(stop, server)
        env = dict(DISPLAY=display, PATH=os.environ['PATH'], HOME=str(work), XDG_SESSION_TYPE='x11',
                   XDG_RUNTIME_DIR=str(work), XDG_STATE_HOME=str(work / 'state'),
                   XDG_CONFIG_HOME=str(work / 'config'), XDG_CACHE_HOME=str(work / 'cache'),
                   PYTHONPATH=os.getenv('PYTHONPATH', ''))

        def spawn(name, *argv):
            log = cleanup.enter_context((work / name).open('wb'))
            proc = subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
            cleanup.callback(stop, proc)
            return proc

        def announced(name, proc, pattern):
            return wait_for(name, lambda: re.search(pattern, (work / name).read_text()), proc, server)[1]

        if args.jwm:
            if os.getpid() > 10:
                raise RuntimeError('Run --jwm in a private PID namespace')
            env.update(JWM_COMPOSITOR_API='glx', LIBGL_ALWAYS_SOFTWARE='1',
                       DBUS_SESSION_BUS_ADDRESS='unix:path=' + str(work / 'absent'))
            subprocess.run([args.jwm, '--backend', 'x11rb', '--gen-config'], env=env,
                           check=True, capture_output=True, timeout=15)
            template = work / 'config/jwm/config_x11.toml'
            text = re.sub(r'^(show_bar|compositor) = .*$', r'\1 = false', template.read_text(), flags=re.M)
            template.write_text(text + '\n[desktop_shell]\nenabled = false\n')
            wm = spawn('wm', args.jwm, '--backend', 'x11rb')
            wait_for('private JWM', (work / 'jwm-ipc.sock').is_socket, wm, server)
            wait_for('WM identity', lambda: 'window id #' in subprocess.check_output(
                ['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'], env=env, text=True), wm, server)

        key = work / 'relay.key'
        subprocess.run([args.binary, 'keygen', '--output', key], env=env, capture_output=True, check=True)
        relay = spawn('relay', args.relay_binary or args.binary, 'relay', '--listen', public + ':0',
                      '--relay-key-file', key, '--phone-id', 'stream', '--phone-listen', public + ':0')
        endpoint = announced('relay', relay, rf'relay listening on ({re.escape(public)}:\d+)')
        host = spawn('host', *host_prefix, args.binary, 'phone', '--allow-input', '--relay', 'stream@' + endpoint,
                     '--relay-key-file', key, *(['--direct-ip', local] if args.direct else []))
        url = announced('host', host, rf'(https://{re.escape(public)}:\d+/)')
        pin = announced('host', host, r'PIN: (\d{8})')
        paint = spawn('motion', sys.executable, '-c', PAINT, 'dense' if args.bandwidth else 'basic',
                      'latency' if args.latency_samples else 'fps')
        browser = cleanup.enter_context(sync_playwright()).chromium.launch(
            executable_path=os.getenv('CHROMIUM_PATH'), args=['--no-proxy-server'])
        cleanup.callback(browser.close)
        page = browser.new_page(ignore_https_errors=True, viewport={'width': 390, 'height': 820},
                                has_touch=True, is_mobile=True)
        page.set_default_timeout(10000)
        page.on('pageerror', lambda error: print('Browser error', error, flush=True))
        if args.slow_start:
            page.add_init_script("""
            // First try finds a busy worker. The second keeps sending
            // data but produces no decoded output despite advertised support.
            const fetchOnce = window.fetch;
            let attempts = 0;
            window.fetch = (...args) => {
                if (args[0] === "/stream" && ++attempts === 1)
                    return Promise.resolve(new Response("", {status: 429}));
                return fetchOnce(...args);
            };
            const decode = VideoDecoder.prototype.decode;
            VideoDecoder.prototype.decode = function(chunk) {
                if (attempts === 2) return;
                return decode.call(this, chunk);
            };
            """)
        page.add_init_script("""
        window.localInputs = [];
        window.paths = [];
        const create = RTCPeerConnection.prototype.createDataChannel;
        RTCPeerConnection.prototype.createDataChannel = function(...args) {
            const ch = create.apply(this, args);
            window.localChannel = ch;
            this.oniceconnectionstatechange = () => paths.push(this.iceConnectionState);
            const send = ch.send.bind(ch);
            ch.send = str => {
                if (JSON.parse(str).op === "input") localInputs.push(JSON.parse(str).id);
                return send(str);
            };
            ch.addEventListener("message", e => {
                if (typeof e.data === "string" && localInputs.includes(JSON.parse(e.data).id))
                    window.inputStatus = JSON.parse(e.data).code;
            });
            return ch;
        };
        let decoded = 0, painted = 0, last = 0;
        const draw = CanvasRenderingContext2D.prototype.drawImage;
        CanvasRenderingContext2D.prototype.drawImage = function(...args) {
            const result = draw.apply(this, args);
            if (this.canvas.id === "video") decoded++;
            return result;
        };
        requestAnimationFrame(function tick() {
            if (decoded > last) painted++;
            last = decoded;
            requestAnimationFrame(tick);
        });
        window.counters = () => [performance.now(), decoded, painted];
        const request = window.fetch;
        window.fetch = async (...args) => {
            if (args[0] === "/feedback" && window.ackDelay)
                await new Promise(resolve => setTimeout(resolve, window.ackDelay));
            const response = await request(...args);
            if (["/direct", "/stream", "/input"].includes(args[0])) paths.push(args[0] + ":" + response.status);
            return response;
        };
        """)
        if args.latency_samples:
            page.add_init_script("""
            let pending = null;
            function marker() {
                const canvas = document.getElementById('video');
                const [r, , b] = canvas.getContext("2d").getImageData(
                    Math.floor(canvas.width * .8), Math.floor(canvas.height * .8), 1, 1).data;
                return r - b > 90 ? 1 : b - r > 90 ? -1 : 0;
            }
            window.armTap = () => {
                const side = marker();
                if (!side) throw new Error("Missing X11 response marker");
                pending = {side, start: 0};
                window.latency = null;
                return side > 0 ? .25 : .75;
            };
            window.addEventListener("pointerdown", () => {
                if (pending) pending.start = performance.now();
            }, true);
            requestAnimationFrame(function tick() {
                const video = document.getElementById("video");
                if (pending?.start && !video.hidden && marker() === -pending.side) {
                    window.latency = performance.now() - pending.start;
                    pending = null;
                }
                requestAnimationFrame(tick);
            });
            """)

        def tap_screen(route):
            # Measure from browser pointerdown to the first animation callback
            # with a matching decoded X11 response. Excludes panel scanout.
            if not args.latency_samples:
                page.tap('#screen')
                return
            samples = []
            for _ in range(args.latency_samples):
                box = page.locator('#screen').bounding_box()
                position = page.evaluate('armTap()')
                page.touchscreen.tap(box['x'] + box['width'] * position, box['y'] + box['height'] / 2)
                page.wait_for_function('() => window.latency !== null')
                samples.append(page.evaluate('window.latency'))
            print(f'{route}: {len(samples)} taps, pointerdown to new X11 marker in canvas '
                  f'median {statistics.median(samples):.0f} ms, max {max(samples):.0f} ms.', flush=True)

        taps = args.latency_samples or 1
        page.goto(url)
        page.fill('#pin', pin)
        with page.expect_response('**/pair') as grant:
            page.tap('#connect')
        if args.jwm:
            assert grant.value.json().get('jwm_shortcuts')
        try:
            page.wait_for_selector('body[data-state=connected] #video:visible')
        except Exception:
            print('Playback state:', page.evaluate('[document.body.dataset.state, window.paths, window.counters?.()]'))
            raise
        assert paint.poll() is None, (work / 'motion').read_text()
        if args.slow_start:
            assert page.evaluate('paths.filter(x => x.startsWith("/stream:")).slice(0, 3)') == [
                '/stream:429', '/stream:200', '/stream:200']
            print('Playback recovered from both a busy worker and a stalled decoder.', flush=True)
        if args.direct:
            try:
                page.wait_for_selector('#route:text("局域网直连")', state='attached')
            finally:
                print('Route transitions:', page.evaluate('paths'), flush=True)
            tap_screen('LAN')
            wait_for('direct input confirmation', lambda: page.evaluate('window.inputStatus === 204'), host)
            assert page.evaluate('localInputs.length') == taps
            assert not page.evaluate('paths.includes("/input:204")')
            page.wait_for_selector('#video[data-target="60"]', timeout=15000)
            before_drop = page.evaluate('paths.filter(x => x === "/stream:200").length')
            if args.netns:
                execute([], 'nft', 'add', 'table', 'ip', 'local')
                execute([], 'nft', 'add', 'chain', 'ip', 'local', 'drop_local',
                        '{ type filter hook output priority 0; policy accept; }')
                execute([], 'nft', 'add', 'rule', 'ip', 'local', 'drop_local',
                        'ip', 'daddr', local, 'meta', 'l4proto', 'udp', 'drop')
            else:
                page.evaluate("window.localChannel.close()")
            wait_for('new relay stream', lambda: page.evaluate(
                'paths.filter(x => x === "/stream:200").length') > before_drop, host)
            page.wait_for_selector('body[data-state=connected] #video:visible')
            assert page.text_content('#route') == '公网中继'
            assert not page.evaluate('paths.includes("/input:204")')
            print('Direct video and direct input, closed local link, HTTPS recovery without input replay passed.', flush=True)
        page.wait_for_selector('#video[data-target="60"]', timeout=15000)
        start = page.evaluate('counters()')
        page.wait_for_timeout(4500)
        end = page.evaluate('counters()')
        seconds = (end[0] - start[0]) / 1000
        decoded = (end[1] - start[1]) / seconds
        painted = (end[2] - start[2]) / seconds
        print(f'{args.geometry} via relay: {decoded:.1f} decoded FPS, {painted:.1f} browser paint intervals/s', flush=True)
        assert painted >= args.min_fps and decoded > 0
        with page.expect_response('**/input') as sent:
            tap_screen('HTTPS relay')
        assert sent.value.status == 204
        if args.bandwidth:
            for rate, fps in [('1700kbit', '24'), ('850kbit', '12'), ('20mbit', '60')]:
                for prefix, interface in (([], 'viewer'), (host_prefix, 'desktop')):
                    execute(prefix, 'tc', 'qdisc', 'replace', 'dev', interface, 'root', 'netem',
                            'delay', '50ms', '7ms', 'rate', rate, 'limit', '200')
                # Poll the actual presentation counters. A switched target
                # should never be enough to pass with no displayed frames.
                page.wait_for_function("""target => {
                    const {fps, target: active} = document.querySelector('#video').dataset;
                    return active === target && Number(fps) >= Math.min(7, target/2);
                }""", arg=fps, timeout=25000)
                page.wait_for_timeout(1200)
                with page.expect_response('**/input') as sent:
                    tap_screen(rate)
                assert sent.value.status == 204
                print(f'{rate}, 100 ms RTT with jitter: reached {fps} FPS target, '
                      f'input reply in {sent.value.request.timing["responseStart"]:.0f} ms.', flush=True)
            degrade(False)
            page.wait_for_timeout(4000)
        if args.netns:
            degrade(True)
        else:
            page.evaluate("window.ackDelay = 480")
        page.wait_for_selector('#video[data-target="12"]')
        if args.netns:
            degrade(False)
        else:
            page.evaluate("window.ackDelay = 0")
        page.wait_for_selector('#video[data-target="30"]', timeout=15000)
        print('Delayed acknowledgements reduced the target to 12 FPS and recovered to 30 FPS.', flush=True)
        page.tap('#zoom')
        page.wait_for_selector('#video[hidden]', state='attached')
        page.wait_for_selector('#detail-quality:not([hidden])', state='attached')
        page.tap('#zoom')
        page.wait_for_selector('#video:visible')
        page.context.set_offline(True)
        page.wait_for_selector('body[data-state=retrying]')
        assert page.is_hidden('#video') and page.is_hidden('#screen') and page.is_disabled('#keyboard')
        page.context.set_offline(False)
        page.wait_for_selector('body[data-state=connected] #video:visible', timeout=20000)
        assert page.evaluate('paths.filter(x => x === "/input:204").length') == taps * (4 if args.bandwidth else 1)
        print('Offline interruption suppressed input, recovered from a fresh frame, no gestures replayed.')
        stop(paint)
        page.wait_for_selector('#video[data-fps="0"]')
        page.tap('#disconnect')
        page.wait_for_selector('#remote', state='hidden')
        assert page.evaluate('document.querySelector("#video").width === 0')
        print('Video, input, sharp zoom, resumed streaming, idle suppression and disconnect passed.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--relay-binary')
    parser.add_argument('--jwm', help='Run the host under a private JWM X11 desktop with real lock checks')
    parser.add_argument('--geometry', default='1920x1080')
    parser.add_argument('--min-fps', type=float, default=0)
    parser.add_argument('--latency-samples', type=int, default=0, choices=range(26), metavar='0..25',
                        help='Measure pointerdown to visible X11 response in the decoded canvas')
    parser.add_argument('--direct', action='store_true', help='Verify an opt-in WebRTC upgrade and fallback')
    parser.add_argument('--slow-start', action='store_true',
                        help='Simulate a busy first request followed by a decoder without output')
    parser.add_argument('--bandwidth', action='store_true',
                        help='Also test downshift and recovery with dense text, rate limits and jitter in --netns')
    parser.add_argument('--netns', action='store_true',
                        help='Use separate virtual interfaces, actual netem and UDP loss in an isolated user namespace')
    args = parser.parse_args()
    if args.bandwidth and not args.netns:
        parser.error('--bandwidth requires --netns')
    with tempfile.TemporaryDirectory() as directory:
        run(args, Path(directory))
