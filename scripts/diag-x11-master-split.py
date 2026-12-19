#!/usr/bin/env python3
"""Test default master split via actual X11 shortcuts on owned synthetic windows."""
import json, os, subprocess, sys, tempfile, time, re, tomllib
from contextlib import ExitStack
from pathlib import Path
from PIL import ImageGrab

BINARY, EVIDENCE = (Path(v).resolve(strict=True) for v in sys.argv[1:])

def wait(label, sample, limit=8.0):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        try:
            flag = sample()
            if flag:
                return flag
        except subprocess.CalledProcessError:
            pass
        time.sleep(.035)
    raise RuntimeError(label)

def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(3)

with tempfile.TemporaryDirectory(prefix='jwm-master-split-') as name, ExitStack() as stack:
    root = Path(name)
    env = {k: v for k, v in os.environ.items() if not k.startswith('JWM_') and
           k not in ('WAYLAND_DISPLAY','WAYLAND_SOCKET','XDG_CURRENT_DESKTOP')}
    env.update(HOME=name, XDG_RUNTIME_DIR=name, XDG_CONFIG_HOME=str(root/'config'),
               XDG_DATA_HOME=str(root/'data'), XDG_CACHE_HOME=str(root/'cache'),
               XDG_STATE_HOME=str(root/'state'))
    def cmd(*args):
        return subprocess.check_output(args, env=env, text=True, timeout=4).strip()
    def xd(*args):
        return cmd('xdotool', *args)
    def create(label, *args):
        log = stack.enter_context((EVIDENCE/(label+'.log')).open('wb'))
        child = subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL,
                                 stdout=log, stderr=subprocess.STDOUT)
        stack.callback(stop,child)
        return child
    def win(title):
        return xd('search','--onlyvisible','--name','^'+title+'$')
    def geometry(window):
        info = dict(line.split('=',1) for line in xd('getwindowgeometry','--shell',window).splitlines()
                    if '=' in line)
        return [int(info[v]) for v in ('X','Y','WIDTH','HEIGHT')]
    def focus(window):
        x,y,w,h = geometry(window)
        xd('mousemove','--window',window,str(w//2),str(h//2),'click','1')
        wait('native focus did not reach requested client',lambda: xd('getwindowfocus','-f')==window)
    def shot(name):
        time.sleep(.08)
        ImageGrab.grab(xdisplay=env['DISPLAY']).convert('RGB').save(EVIDENCE/(name+'.png'))

    cmd(BINARY, '--gen-config')
    cfg = root/'config/jwm/config_x11.toml'
    keys = tomllib.loads(cfg.read_text()).get("keybindings",{}).get("keys",[])
    selected = [k for k in keys if k.get("function") in ("setmfact","resize_horizontal")
                and k.get("key") in ("h","l","Left","Right")]
    print(json.dumps(dict(receipt='generated-layout-keys-read-only', keys=selected)),flush=True)
    wm = create('jwm', BINARY, '--backend', 'x11rb')
    wait('window manager did not take the private display',
         lambda: wm.poll() is None and bool(re.search(r'0x[1-9a-f][0-9a-f]*',
                                          cmd('xprop','-root','_NET_SUPPORTING_WM_CHECK'))))
    first = create('client-a','xterm','-T','JWM Split A','-e','sleep','45')
    wa = wait('first tile missing',lambda:win('JWM Split A'))
    single_wide = wait('first tile should fill the workspace',
                       lambda: (g if (g:=geometry(wa))[2]>1000 else None))
    second = create('client-b','xterm','-T','JWM Split B','-e','sleep','45')
    wb = wait('second tile missing',lambda:win('JWM Split B'))
    def tiled():
        ordered = sorted([(window,geometry(window)) for window in (wa,wb)],key=lambda row:row[1][0])
        left,right = ordered[0][1],ordered[1][1]
        return ordered if 220 < left[2] < 1000 and 220 < right[2] < 1000 and right[0]-left[0]>200 else None
    def stable(label, read):
        last = None
        since = time.monotonic()
        def sample():
            nonlocal last,since
            value = read()
            now = time.monotonic()
            if value != last:
                last = value
                since = now
            if value and now - since >= .30:
                return value
        return wait(label,sample)

    initial = stable('two side-by-side tiles did not settle',tiled)
    master, sub = initial[0][0], initial[1][0]
    focus(sub)
    initial = stable('focused tiled pair did not settle',tiled)
    assert initial[0][0] == master and xd('getwindowfocus','-f') == sub
    shot('01-stack-focused')
    print(json.dumps(dict(receipt='first-native-tiled-pair', initial=initial,
                          focus=xd('getwindowfocus','-f'))),flush=True)
    xd('key','--clearmodifiers','Alt_L+h')
    after_h = stable('post Alt+H layout did not settle',tiled)
    left_delta = initial[0][1][2] - after_h[0][1][2]
    right_delta = after_h[1][1][2] - initial[1][1][2]
    assert xd('getwindowfocus','-f') == sub
    print(json.dumps(dict(receipt='after-native-alt-h', observed=after_h,
                          deltas=[left_delta,right_delta],focus=sub)),flush=True)
    shot('02-master-narrower-stack-still-focused')
    assert 20 <= left_delta <= 40 and 20 <= right_delta <= 40, (left_delta,right_delta)
    xd('key','--clearmodifiers','Alt_L+l')
    after_l = stable('post Alt+L layout did not settle',tiled)
    assert xd('getwindowfocus','-f') == sub
    print(json.dumps(dict(receipt='after-native-alt-l', observed=after_l,focus=sub)),flush=True)
    assert all(abs(x-y)<=1 for old,new in zip(initial,after_l) for x,y in zip(old[1],new[1])), (initial,after_l)
    shot('03-split-restored')
    # A third real client exercises master split while a floating client has
    # focus. Prove it left tiling by the restored two-client rectangles.
    third = create('client-floating','xterm','-T','JWM Float C','-e','sleep','45')
    wc = wait('third native client missing',lambda:win('JWM Float C'))
    with_third = stable('three-tile layout did not settle',lambda:[geometry(k) for k in (wa,wb,wc)])
    assert any(abs(g[3]-dict(initial)[window][3])>100
               for window,g in zip((wa,wb),with_third)), with_third
    focus(wc)
    xd('key','--clearmodifiers','Alt_L+Control_L+space')
    float_initial = stable('togglefloat did not restore the original pair',tiled)
    assert float_initial == initial, (float_initial,initial)
    assert xd('getwindowfocus','-f') == wc
    floating = geometry(wc)
    shot('04-floating-focused')
    xd('key','--clearmodifiers','Alt_L+h')
    float_h = stable('split with floating focus did not settle',tiled)
    assert float_h == after_h and geometry(wc)==floating, (float_h,after_h,geometry(wc),floating)
    assert xd('getwindowfocus','-f') == wc
    shot('05-floating-focused-master-smaller')
    xd('key','--clearmodifiers','Alt_L+l')
    float_l = stable('restored split with floating focus did not settle',tiled)
    assert float_l == initial and geometry(wc)==floating
    assert xd('getwindowfocus','-f') == wc
    print(json.dumps(dict(receipt='floating-focus-real-layout',initial=float_initial,
                          after_h=float_h,after_l=float_l,focused=wc,
                          floating_geometry_unchanged=floating)),flush=True)
    stop(third)
    solo, remaining = (first,wb) if sub==wa else (second,wa)
    stop(solo)
    one = stable('remaining tile did not take full width',
               lambda: (g if (g:=geometry(remaining))[2] >= single_wide[2]-1 else None))
    focus(remaining)
    xd('key','--clearmodifiers','Alt_L+h')
    still_full = stable('singleton layout did not settle',lambda:geometry(remaining))
    assert abs(still_full[2]-one[2])<=1
    shot('06-singleton')
    print(json.dumps(dict(native='X11 Xvfb',normal_generated_config=True,initial=initial,
                          stack_focus=sub,after_h=after_h,after_l=after_l,
                          singleton_initial=one,singleton_after_alt_h=still_full)),flush=True)
