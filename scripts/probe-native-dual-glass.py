#!/usr/bin/env python3
"""Read two independent Wayland outputs; never reads or changes the host seat."""
import csv
import io
import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path
from PIL import Image

def pointer_witness(connector, state_path):
    import gi
    gi.require_version("Gtk", "4.0")
    gi.require_version("Gdk", "4.0")
    gi.require_foreign("cairo")
    from gi.repository import Gdk, Gtk
    app = Gtk.Application(application_id="org.jwm.PrivateDualPointerWitness")

    def start(app):
        monitors = Gdk.Display.get_default().get_monitors()
        matches = [monitors.get_item(i) for i in range(monitors.get_n_items())
                   if monitors.get_item(i).get_connector() == connector]
        assert len(matches) == 1, connector
        win = Gtk.ApplicationWindow(application=app)
        win.set_title("Private mixed-DPI pointer witness")
        area = Gtk.DrawingArea()
        # Flat witness: only the actual cursor moves between captures.
        def paint(_area, canvas, _width, _height):
            canvas.set_source_rgb(.06, .29, .37)
            canvas.paint()

        area.set_draw_func(paint)
        sensor = Gtk.EventControllerMotion.new()

        def motion(_sensor, x, y):
            sample = [connector, x, y, area.get_width(), area.get_height(), time.monotonic()]
            temp = state_path.with_suffix(".tmp")
            temp.write_text(json.dumps(sample))
            temp.replace(state_path)

        sensor.connect("motion", motion)
        sensor.connect("enter", motion)
        area.add_controller(sensor)
        win.set_child(area)
        win.fullscreen_on_monitor(matches[0])
        win.present()

    app.connect("activate", start)
    return app.run([sys.argv[0]])


if len(sys.argv) == 4 and sys.argv[1] == "--pointer-witness":
    raise SystemExit(pointer_witness(sys.argv[2], Path(sys.argv[3])))

sock, out, info = map(Path, sys.argv[1:])
heads = os.environ["JWM_EXPECTED_VKMS_HEADS"].split()
assert len(set(heads)) == 2 and all(re.fullmatch(r"Virtual-\d+", h) for h in heads)

def command(*argv):
    return subprocess.check_output(argv, text=True, timeout=12)

def ipc(kind, name):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(str(sock))
        client.sendall(json.dumps({kind: name, "args": {}}).encode() + b"\n")
        with client.makefile("rb") as stream:
            frame = json.loads(stream.readline(1048576))
    assert frame["success"], frame
    return frame.get("data")

def snapshot(label, expected):
    txt = command("wlr-randr")
    (out / f"{label}-wlr-randr.txt").write_text(txt)
    blocks = dict(re.findall(r"(?ms)^(Virtual-\d+)[^\n]*\n(.*?)(?=^Virtual-\d+|\Z)", txt))
    assert set(blocks) == set(heads), txt
    observed = {}
    for head in heads:
        body = blocks[head]
        match = re.search(r"(?m)^\s*Scale:\s*([0-9.]+)\s*$", body)
        pos = re.search(r"(?m)^\s*Position:\s*(-?\d+),\s*(-?\d+)\s*$", body)
        assert match and pos, (head, body)
        observed[head] = [float(match[1]), int(pos[1]), int(pos[2])]
    assert observed == expected, (observed, expected)
    raw = command("wayland-info")
    (out / f"{label}-wayland-info.txt").write_text(raw)
    assert len(re.findall(r"interface: 'wl_output'", raw)) == 2
    return observed

before = info.read_text()
assert set(re.findall(r"(?m)^\s+name: (Virtual-\d+)$", before)) == set(heads)
a, b = heads
(out / "before-layout-wlr-randr.txt").write_text(command("wlr-randr"))
tool = Path(__file__).with_name(".probe-vkms-dual-layout")
(out / "position-and-scale-receipt.txt").write_text(command(str(tool), a, b))
time.sleep(.6)
layout = snapshot("mixed", {a: [1.0, 0, 0], b: [1.5, 1024, 0]})

def private_input(request):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(os.environ["JWM_POINTER_FIXTURE_SOCKET"])
        client.sendall((request + "\n").encode())
        with client.makefile("rb") as stream:
            assert stream.readline() == b"ok\n"

def private_move(x, y=0):
    assert abs(x) <= 180 and abs(y) <= 180
    private_input(f"move {x} {y}")

context = ipc("query", "get_execution_context")
(out / "execution-context.json").write_text(json.dumps(context, indent=2))
by_connector = {m["connector"]: m for m in context["monitors"]}
assert set(by_connector) == set(heads), context
assert by_connector[a]["geometry"] == [0, 0, 1024, 768]
assert by_connector[b]["geometry"] == [1024, 0, 1024, 768]
tokens = {head: by_connector[head]["monitor_token"] for head in heads}

def move_to(expected, x):
    records = []
    for _ in range(20):
        fresh = ipc("query", "get_execution_context")
        token = fresh["selected_monitor_token"]
        assert token in tokens.values(), token
        records.append(token)
        if token == tokens[expected]:
            (out / f"{expected}-focus-receipt.json").write_text(json.dumps(records, indent=2))
            return
        private_move(x)
        time.sleep(.12)
    (out / f"{expected}-focus-receipt.json").write_text(json.dumps(records, indent=2))
    raise RuntimeError(f"native pointer never switched focus to {expected}")

def capture_phase(label, expected):
    focus_before = ipc("query", "get_execution_context")["selected_monitor_token"]
    assert focus_before == tokens[expected]
    ipc("command", "control_center")
    assert ipc("query", "get_system_ui") == {"active": True, "kind": "control_center"}
    time.sleep(.8)
    captures, active, glyphs = {}, [], {}
    for head, scale in ((a, 1.0), (b, 1.5)):
        path = out / f"{label}-{head}-hub.png"
        command("grim", "-s", str(scale), "-o", head, str(path))
        with Image.open(path) as png:
            dims = list(png.size)
            assert all(abs(n-e) <= 2 for n, e in zip(dims, (1024, 768), strict=True)), (head, dims)
        tsv = command("tesseract", str(path), "stdout", "--psm", "11", "tsv")
        (out / f"{label}-{head}-ocr.tsv").write_text(tsv)
        words = dict((row["text"], row) for row in csv.DictReader(io.StringIO(tsv), delimiter="\t") if row["text"])
        if "JWM" in words and "Notifications" in words:
            active.append(head)
            glyphs = {word: int(words[word]["height"]) for word in ("JWM", "Notifications")}
        captures[head] = dims
    assert active == [expected] and all(h > 0 for h in glyphs.values()), (active, captures, expected)
    ipc("command", "control_center")
    assert not ipc("query", "get_system_ui")["active"]
    return {"captures": captures, "panel_output": expected, "title_row_heights": glyphs}


def named_box(tsv, label):
    matches = [row for row in csv.DictReader(io.StringIO(tsv), delimiter="\t")
               if row["text"] == label]
    assert len(matches) == 1, (label, matches)
    return {key: int(matches[0][key]) for key in ("left", "top", "width", "height")}

def wait_value(callback, label):
    end = time.monotonic() + 12
    while time.monotonic() < end:
        if value := callback():
            return value
        time.sleep(.08)
    raise RuntimeError(f"No verified {label}")

def click_right_output(head):
    pointer_file = out / "pointer-witness.json"
    box = named_box((out / f"right-focused-{head}-ocr.tsv").read_text(), "Notifications")
    midpoint = (box["left"] + box["width"]/2, box["top"] + box["height"]/2)
    log = out / "pointer-witness.log"
    with log.open("w") as stream:
        witness = subprocess.Popen([sys.executable, __file__, "--pointer-witness", head, str(pointer_file)],
                                   env={**os.environ, "GDK_BACKEND":"wayland", "GTK_A11Y":"none"},
                                   stdout=stream, stderr=stream)
        try:
            def sample(newer=0):
                assert witness.poll() is None, log.read_text()
                if not pointer_file.exists():
                    return None
                name, x, y, width, height, epoch = json.loads(pointer_file.read_text())
                assert name == head and 650 <= width <= 1030 and 490 <= height <= 775, (name, width, height)
                assert 0 <= x < width and 0 <= y < height, (x, y, width, height)
                return (x, y, width, height, epoch) if epoch > newer else None

            for _ in range(30):
                if sample():
                    break
                private_move(12, 12)
                time.sleep(.15)
            position = wait_value(sample, "monitor-local GTK pointer coordinates")

            def shot(label):
                path = out / f"{head}-{label}.png"
                command("grim", "-s", "1.5", "-o", head, str(path))
                with Image.open(path) as source:
                    assert source.size == (1024, 768), source.size
                    return path, source.convert("RGB")

            def rough(receipt):
                x,y,w,h,_ = receipt
                return (round(x*1024/w), round(y*768/h))

            # Isolate the real cursor stencil at two positions on a static GTK witness.
            _, first = shot("cursor-template-a")
            old = position
            private_move(105 if old[0]<old[2]/2 else -105,
                         96 if old[1]<old[3]/2 else -96)
            position = wait_value(lambda: sample(old[-1]), "second native cursor event")
            time.sleep(.35)
            _, second = shot("cursor-template-b")
            seeds = [rough(old), rough(position)]
            assert max(abs(x-y) for x,y in zip(*seeds,strict=True)) > 70, seeds

            def signature(src, reference, seed):
                sx,sy = seed
                hits = []
                for y in range(max(0,sy-34),min(768,sy+35)):
                    for x in range(max(0,sx-34),min(1024,sx+35)):
                        px, other = src.getpixel((x,y)), reference.getpixel((x,y))
                        if max(abs(a-b) for a,b in zip(px,other,strict=True)) < 36:
                            continue
                        if min(px) >= 240:
                            hits.append((x,y,1))
                        elif max(px) <= 12:
                            hits.append((x,y,0))
                assert 30 <= len(hits) <= 1200, (seed,len(hits))
                x0,y0 = min(x for x,_,_ in hits),min(y for _,y,_ in hits)
                assert 5 <= max(x for x,_,_ in hits)-x0 <= 41
                assert 7 <= max(y for _,y,_ in hits)-y0 <= 47
                return [x0,y0], {(x-x0,y-y0,v) for x,y,v in hits}

            tip1, sig1 = signature(first,second,seeds[0])
            tip2, sig2 = signature(second,first,seeds[1])
            stencil = sorted(sig1 & sig2)
            counts = [sum(v == k for _, _, v in stencil) for k in (0, 1)]
            # A real fractional-scale cursor may have a dark fill and very
            # few pure-white pixels after filtering. Retain independent
            # position sampling, shape extent, and distinct-match rejection.
            balanced = min(counts) >= 8
            dark_dominant = counts[0] >= 48 and 4 <= counts[1] < 8
            assert len(stencil) >= 24 and (balanced or dark_dominant), (tip1, tip2, counts)
            (out / "cursor-stencil.json").write_text(json.dumps(
                {"dark": counts[0], "light": counts[1], "tips": [tip1, tip2],
                 "mode": "balanced" if balanced else "dark-dominant"}))

            bias1 = [tip1[i]-seeds[0][i] for i in range(2)]
            bias2 = [tip2[i]-seeds[1][i] for i in range(2)]
            assert all(abs(a-b)<=10 for a,b in zip(bias1,bias2,strict=True)), (bias1,bias2)
            bias = [(a+b)/2 for a,b in zip(bias1,bias2,strict=True)]

            # GTK coordinates are a rough positioning aid only. The final target
            # is measured from actual images and verified by the resulting IPC state.
            for _ in range(50):
                guess = rough(position)
                ex,ey = [midpoint[i]-bias[i]-guess[i] for i in range(2)]
                if max(abs(ex),abs(ey)) <= 4:
                    break
                step = lambda e: max(-60,min(60,round(e*.45))) if abs(e)>3 else 0
                epoch = position[-1]
                private_move(step(ex),step(ey))
                position = wait_value(lambda: sample(epoch), "fresh GTK pointer event")
            else:
                raise RuntimeError(f"Pointer did not reach screenshot target: {position}, {midpoint}")

            def locate_witness(frame, seed):
                sx,sy = seed
                scores=[]
                for y in range(max(0,sy-28),min(768-48,sy+29)):
                    for x in range(max(0,sx-28),min(1024-42,sx+29)):
                        score=0
                        for dx,dy,white in stencil:
                            px=frame.getpixel((x+dx,y+dy))
                            score += (min(px)>=235 if white else max(px)<=18)
                        scores.append((score,x,y))
                score,x,y=max(scores)
                far=max(v for v,tx,ty in scores if max(abs(x-tx),abs(y-ty))>3)
                assert score >= len(stencil)*.83 and score-far >= max(4,len(stencil)*.1), (score,far,len(stencil))
                return [x,y],score

            time.sleep(.28)
            _, frame = shot("cursor-target-witness")
            witness_tip, witness_score = locate_witness(frame,[round(x+b) for x,b in zip(rough(position),bias,strict=True)])
            assert ipc("query", "get_execution_context")["selected_monitor_token"] == tokens[head]
            ipc("command", "control_center")
            assert ipc("query", "get_system_ui")["kind"] == "control_center"
            time.sleep(.65)
            # Client and compositor cursors can have different size and hotspot.
            # Verify the compositor's own silhouette at two positions instead.
            offset = 105 if witness_tip[0] < 512 else -105
            private_move(offset, 0)
            time.sleep(.40)
            _, cursor_away = shot("cursor-away-on-live-panel")
            assert ipc("query", "get_system_ui")["kind"] == "control_center"
            assert ipc("query", "get_execution_context")["selected_monitor_token"] == tokens[head]
            private_move(-offset, 0)
            time.sleep(.40)
            before, frame = shot("before-native-click")

            def movement_component(seed):
                sx,sy = seed
                pts = {(x,y) for y in range(max(0,sy-40),min(768,sy+72))
                       for x in range(max(0,sx-40),min(1024,sx+58))
                       if max(abs(a-b) for a,b in zip(frame.getpixel((x,y)),
                                                     cursor_away.getpixel((x,y)),strict=True))>=36}
                assert 120 <= len(pts) <= 1600, (seed,len(pts))
                x0,y0 = min(x for x,_ in pts),min(y for _,y in pts)
                assert 8 <= max(x for x,_ in pts)-x0 <= 40
                assert 12 <= max(y for _,y in pts)-y0 <= 57
                return [x0,y0],{(x-x0,y-y0) for x,y in pts}

            pixels, product_stencil = movement_component(witness_tip)
            displaced, moved_stencil = movement_component([witness_tip[0]+offset,witness_tip[1]])
            displacement = [b-a for a,b in zip(pixels,displaced,strict=True)]
            assert abs(displacement[0]-offset) <= 2 and abs(displacement[1]) <= 2, displacement
            overlap = len(product_stencil & moved_stencil)/len(product_stencil | moved_stencil)
            assert overlap >= .85, (pixels,displaced,overlap)
            fresh = box
            for tip in (witness_tip,pixels):
                assert fresh["left"] <= tip[0] < fresh["left"]+fresh["width"], (tip,fresh)
                assert fresh["top"] <= tip[1] < fresh["top"]+fresh["height"], (tip,fresh)
            assert "JWM" in command("tesseract",str(before),"stdout","--psm","11").split()
            (out / "pointer-calibration.json").write_text(json.dumps(
                {"widget_sample":position,"template_points":len(stencil),"template_tips":[tip1,tip2],
                 "witness_tip":witness_tip,"product_tip":pixels,"witness_score":witness_score,
                 "live_displaced_tip":displaced,"live_displacement":displacement,"live_mask_overlap":overlap,
                 "live_mask_size":len(product_stencil),
                 "source":"two translated compositor cursor silhouettes"},indent=2))
            private_input("click")
            reply = wait_value(lambda: (ui if (ui := ipc("query", "get_system_ui")) == {"active": True, "kind": "notification_center"} else None),
                               "Notifications after one native click")
            (out / "native-click-receipt.json").write_text(json.dumps(
                {"expected_head": head, "pointer_physical_in_output": pixels, "ocr_box": fresh, "target": reply}, indent=2))
            # Sparse full-output OCR fragments intact panel lines. Keep both raw
            # settled frames and read the isolated upper panel as a text block.
            expected = ["! notifications", "no notifications", "esc close"]
            for frame_index in (1, 2):
                time.sleep(.28)
                assert ipc("query", "get_system_ui") == {"active": True, "kind": "notification_center"}
                assert ipc("query", "get_execution_context")["selected_monitor_token"] == tokens[head]
                empty = out / (f"{head}-notifications.png" if frame_index == 1
                               else f"{head}-notifications-confirm.png")
                command("grim", "-s", "1.5", "-o", head, str(empty))
                crop = out / f"{head}-notifications-ocr-{frame_index}.png"
                with Image.open(empty) as png:
                    assert png.size == (1024,768), png.size
                    panel = png.crop((225,25,800,132))
                    panel.resize((panel.width*2,panel.height*2),Image.Resampling.LANCZOS).save(crop)
                empty_text = command("tesseract",str(crop),"stdout","--psm","6")
                (out / f"empty-notifications-ocr-{frame_index}.txt").write_text(empty_text)
                lines = [" ".join(line.casefold().split()) for line in empty_text.splitlines() if line.strip()]
                assert lines == expected, (frame_index,empty_text)
            ipc("command", "control_center")
            assert not ipc("query", "get_system_ui")["active"]
        finally:
            witness.terminate()
            witness.wait(timeout=5)


def exercise_volume_drag(head, screenshot, receipt, state_file):
    # Derive track width from the native blue/gray rail, not widget geometry.
    with Image.open(screenshot) as source:
        frame = source.convert("RGB")
    label, percent = receipt["volume_label"], receipt["volume_percent"]
    lo, hi = label["left"] + label["width"] + 15, percent["left"] - 10
    row = label["top"] + label["height"] // 2
    def blue(x, y):
        r, g, b = frame.getpixel((x, y))
        return r < 115 and g >= r + 35 and b >= g + 45
    scan = {y:sum(blue(x,y) for x in range(lo,hi)) for y in range(row-4,row+6)}
    plateau = max(scan.values())
    rail_band = [y for y,count in scan.items() if count >= plateau*.98]
    assert plateau >= 160 and 4 <= len(rail_band) <= 10
    assert rail_band == list(range(rail_band[0],rail_band[-1]+1)), scan
    rail_y = rail_band[len(rail_band)//2]
    fill = [x for x in range(lo, hi) if blue(x, rail_y)]
    assert len(fill) >= 160 and fill[-1]-fill[0]+1 <= len(fill)+4, (rail_y, fill[:5], fill[-5:])
    left = fill[0]
    def dimmed(x):
        c = frame.getpixel((x,rail_y))
        a = frame.getpixel((x,rail_y-7))
        b = frame.getpixel((x,rail_y+7))
        return (sum(a)+sum(b))/2 - sum(c) >= 26
    dim = [x for x in range(fill[-1]+20,hi) if dimmed(x)]
    assert len(dim) >= 45 and dim[-1]-dim[0]+1 <= len(dim)+4, dim
    right = dim[-1]
    width = right-left
    assert 200 <= width <= 480 and .70 <= (fill[-1]-left)/width <= .79, (left,right,fill[-1])
    def goal(level):
        return round(left + width*level/100)

    pointer = json.loads((out/"pointer-calibration.json").read_text())
    start_x,start_y = pointer["product_tip"]
    start_y -= 100  # The prior private move to the title.
    before_click = out/f"{head}-before-native-click.png"
    with Image.open(before_click) as source:
        ref = source.convert("RGB")
    origin_x,origin_y = pointer["product_tip"]
    mask = [(dx,dy) for dx in range(33) for dy in range(35)
            if max(ref.getpixel((origin_x+dx,origin_y+dy)))<=18]
    assert len(mask) >= 35
    def move_relative(dx,dy):
        while dx or dy:
            sx,sy = max(-105,min(105,dx)),max(-105,min(105,dy))
            private_move(sx,sy)
            dx,dy = dx-sx,dy-sy
            time.sleep(.11)
    target = goal(55)
    move_relative(target-start_x,rail_y-start_y)
    def visible_tip(label):
        aim = out/f"{head}-{label}.png"
        command("grim","-s","1.5","-o",head,str(aim))
        with Image.open(aim) as source:
            snap = source.convert("RGB")
        # The calibrated black cursor outline remains distinct on both the
        # card and the output background. Sparse checks precede the full mask.
        px = snap.load()
        seeds = mask[::23]
        candidates=[]
        for v in range(35,730):
            for u in range(130,870):
                if max(px[u+seeds[0][0],v+seeds[0][1]])>23:
                    continue
                if sum(max(px[u+dx,v+dy])<=23 for dx,dy in seeds) < len(seeds)-2:
                    continue
                score=sum(max(px[u+dx,v+dy])<=23 for dx,dy in mask)
                candidates.append((score,u,v))
        assert candidates, label
        matched,u,v = max(candidates)
        far=max((s for s,x,y in candidates if max(abs(x-u),abs(y-v))>4),default=0)
        assert matched >= len(mask)*.73 and matched-far >= len(mask)*.12, (label,matched,far,len(mask),u,v)
        return u,v
    for index in range(8):
        x,y=visible_tip(f"before-volume-press-{index}")
        # Allow only the independently observed rail pixels. Choosing the
        # first maximal scanline can wrongly identify its top as its center.
        press_expected=round(100*(x-left)/width)
        if abs(press_expected-55) <= 1 and y in rail_band[1:-1]:
            break
        step = lambda diff: int(round(diff*.62)) if abs(diff)>3 else 0
        move_relative(step(target-x),step(rail_y-y))
    else:
        raise AssertionError("could not align private cursor to the visible volume rail")
    initial = json.loads(state_file.read_text())
    assert initial == {"level":75,"muted":False,"writes":[]}
    def level_after(count):
        def read():
            state = json.loads(state_file.read_text())
            assert not state["muted"]
            if len(state["writes"]) >= count:
                assert len(state["writes"]) == count and state["writes"][-1]==["volume",state["level"]], state
                return state
        return wait_value(read, f"volume write #{count}")
    private_input("press")
    try:
        first = level_after(1)
        assert abs(first["level"]-press_expected) <= 3, (press_expected,first)
        # A settled one-axis packet traversed about 0.8 pixels/unit in
        # the previous native proof. Keep a single packet and judge the
        # resulting cursor from pixels, not this aiming multiplier.
        request_x=max(1,min(102,round((goal(81)-x)*1.13)))
        private_move(request_x,0)
        last = level_after(2)
        end_x,end_y=visible_tip("volume-held")
        end_expected = round(100*(end_x-left)/width)
        (out/"volume-held-receipt.json").write_text(json.dumps(
            {"start":[x,y],"end":[end_x,end_y],"request_x":request_x,"expected":end_expected,
             "press":first,"held":last},indent=2))
    finally:
        private_input("release")
        time.sleep(.65)
        settled = json.loads(state_file.read_text())
        (out/"volume-release-state.json").write_text(json.dumps(settled,indent=2))
    assert settled == last, ("release emitted another write", last, settled)
    command("grim","-s","1.5","-o",head,str(out/f"{head}-volume-released.png"))
    assert 72 <= end_expected <= 92 and abs(end_y-y) <= 3, (end_x,end_y,end_expected,last)
    assert abs(last["level"]-end_expected) <= 3, (end_expected,last)
    return {"rail": [left,right,rail_y],"screen_cursor_at_press":[x,y],"screen_cursor_while_held":[end_x,end_y],
            "observed_rail_band":rail_band,"expected_from_measured_press":press_expected,
            "expected_from_measured_drag":end_expected,"press":first,"drag":last,"released":settled,"release_duplicate_writes":0}


def capture_volume_track(head):
    """Read-only mixed-scale calibration before a separate drag experiment."""
    audio = Path(os.environ["JWM_VOLUME_FIXTURE_ROOT"]).resolve(strict=True)
    assert audio.name == "volume-fixture" and audio.parent.name.startswith("jwm-appearance-")
    state = audio / "state.json"
    expected = {"level": 75, "muted": False, "writes": []}
    assert json.loads(state.read_text()) == expected
    assert ipc("query", "get_execution_context")["selected_monitor_token"] == tokens[head]
    assert not ipc("query", "get_system_ui")["active"]
    ipc("command", "control_center")
    try:
        assert ipc("query", "get_system_ui") == {"active": True, "kind": "control_center"}
        # Leave the wheel over the non-adjustment card title. The cursor was
        # measured in the Notifications row before opening this same card.
        private_move(0, -100)
        for attempt in range(25):
            time.sleep(.30)
            screenshot = out / f"{head}-volume-track-{attempt}.png"
            command("grim", "-s", "1.5", "-o", head, str(screenshot))
            with Image.open(screenshot) as pixels:
                assert pixels.size == (1024, 768)
            tsv = command("tesseract", str(screenshot), "stdout", "--psm", "11", "tsv")
            (out / f"{head}-volume-track-{attempt}.tsv").write_text(tsv)
            rows = [row for row in csv.DictReader(io.StringIO(tsv), delimiter="\t") if row["text"]]
            matches = [row for row in rows if row["text"].casefold() == "volume"]
            for label in matches:
                y = float(label["top"]) + float(label["height"]) / 2
                same_line = [row for row in rows
                             if abs(float(row["top"]) + float(row["height"]) / 2 - y) <= 7]
                suffixes = [row for row in same_line if row["text"] == "75%"]
                if len(suffixes) == 1 and int(suffixes[0]["left"]) > int(label["left"]):
                    assert ipc("query","get_execution_context")["selected_monitor_token"] == tokens[head]
                    assert json.loads(state.read_text()) == expected
                    receipt = {"head": head, "scale": 1.5, "frame": screenshot.name,
                               "volume_label": {k: int(label[k]) for k in ("left","top","width","height")},
                               "volume_percent": {k: int(suffixes[0][k]) for k in ("left","top","width","height")},
                               "fixture_state": expected, "navigation_steps": attempt,
                               "navigation_route": "initial" if not attempt else "private-wheel-over-title"}
                    (out/"volume-calibration.json").write_text(json.dumps(receipt, indent=2)+"\n")
                    receipt["native_drag"] = exercise_volume_drag(head,screenshot,receipt,state)
                    return receipt
            if attempt < 24:
                private_input("wheel -1")
            assert json.loads(state.read_text()) == expected, "navigation unexpectedly wrote fixture audio"
        raise RuntimeError("could not prove 75% and Volume were rendered in the same native right-output row")
    finally:
        ipc("command", "control_center")
        assert not ipc("query", "get_system_ui")["active"]
        assert not (audio/"denied.log").exists(), "fixture rejected an audio command"


move_to(a, -160)
private_move(100, 110)
left = capture_phase("left-focused", a)
move_to(b, 180)
right = capture_phase("right-focused", b)
for word, height in left["title_row_heights"].items():
    ratio = right["title_row_heights"][word] / height
    assert 1.20 <= ratio <= 1.80, (word, left, right, ratio)
click_right_output(b)
volume_calibration = capture_volume_track(b)
move_to(a, -180)
report = {"status": "passed", "scope": "isolated dual-output VKMS with software GL; real relative pointer focus, panel paints and one private evdev click, no hardware",
          "layout": layout, "left": left, "right": right, "focus_restored": a, "volume_calibration": volume_calibration, "native_click": json.loads((out / "native-click-receipt.json").read_text())}
(out / "dual-glass.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report))
