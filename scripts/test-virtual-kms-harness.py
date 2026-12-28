#!/usr/bin/env python3
"""Exercise the virtual KMS evidence checks without a VM or display."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location("virtual_kms", Path(__file__).with_name("test-virtual-kms.py"))
KMS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(KMS)


def snapshot(session, primary_frames, *generations):
    outputs, rows = [], []
    for index, generation in enumerate(generations):
        name = f"Virtual-{index + 1}"
        mhz = [74993, 59870, 60004][index]
        outputs.append(dict(name=name, refresh_mhz=mhz))
        frames = primary_frames if not index else 2
        rows.append(dict(output_name=name, output_generation=generation,
                         frame_pending=False, refresh_interval_ms=1e6 / mhz,
                         last_vblank_monotonic_ms=1000 + index,
                         flips=dict(queued=frames, completed=frames, cancelled=0, stale_events=0,
                                    queue_failures=0, unmeasured=0)))
    return dict(outputs=outputs, presentation_timing=dict(outputs=rows, session_started_ns=session))


def prime_state(w, h, slot="0000:00:02.0"):
    return [
        "crtc=crtc-0", "fb=41", "allocated by = jwm", "format=XR24 little-endian", "modifier=0x0",
        f"size[0]={w}x{h}", f"pitch[0]={w*4}", "imported=yes", "active=1",
        "connector[36]: VGA-1", "crtc=crtc-0", "Dma-buf Objects:",
        f"{w*h*4:08} 0 0 5 virtio_gpu 6 <none>", "Attached Devices:", slot]


class DesktopTests(unittest.TestCase):
    def test_control_retry_requires_fresh_window_pixels_and_click(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            window = dict(id=7, name="Control · Click to control", **{"class": "jwm-remote-desktop"})
            data = dict(retry_initial=dict(data=[window]), retry_second=dict(data=[window | dict(id=8)]),
                        retry_counts=[2, 1])
            red = KMS.Image.new("RGB", KMS.PRIMARY, "#ef2020")
            red.save(root / "retry_red.png")
            KMS.Image.new("RGB", KMS.PRIMARY, "#20ef20").save(root / "retry_green.png")
            self.assertTrue(KMS.validate_control_retry(data.__getitem__, root)["fresh_click"])
            for bad in [dict(retry_counts=[1, 0]), dict(retry_counts=[3, 2]),
                        dict(retry_second=data["retry_initial"]), dict(retry_second=dict(data=[])),
                        dict(retry_second=dict(data=[window | dict(id=8, name="Control · Grabbed")]))]:
                with self.assertRaises(RuntimeError):
                    KMS.validate_control_retry((data | bad).__getitem__, root)
            red.save(root / "retry_green.png")
            with self.assertRaises(RuntimeError):
                KMS.validate_control_retry(data.__getitem__, root)

    def test_remote_recovery_rejects_a_replacement_window_or_old_image(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base = {"id": 7, "class": "jwm-remote-desktop", "x": 5, "y": 5,
                    "w": 1008, "h": 752, "name": "View only · Clipboard off"}
            data = {}
            KMS.Image.new("RGB", KMS.PRIMARY, KMS.BACKGROUND).save(root / "remote_away.png")
            for step in ("initial", "frozen", "resumed", "returned"):
                window = base.copy()
                if step == "frozen":
                    window["name"] += " · Disconnected"
                data["recovery_" + step] = {"data": [window]}
                color = {"resumed": "#20ef20", "returned": KMS.BLUE}.get(step, "#ef2020")
                KMS.Image.new("RGB", (1024, 768), color).save(root / f"remote_{step}.png")
            self.assertTrue(KMS.validate_remote_recovery(data.__getitem__, root)["same_window"])
            for step, key, value in (("frozen", "name", base["name"]), ("resumed", "id", 8),
                                     ("resumed", "w", 502), ("resumed", "name", "Control")):
                bad = {"data": [base | {key: value}]}
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_recovery((data | {"recovery_" + step: bad}).__getitem__, root)
            KMS.Image.new("RGB", (1024, 768), "#ef2020").save(root / "remote_resumed.png")
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_recovery(data.__getitem__, root)

    def test_portrait_viewer_checks_actual_image_and_letterbox(self):
        frame = KMS.Image.new("RGB", KMS.PRIMARY, "black")
        frame.paste("white", (230, 8, 794, 760))
        KMS.validate_portrait_viewer(frame, "xcb", [752, 564])
        for bounds, color in [((748, 8, 794, 760), "black"), ((160, 8, 230, 760), "white")]:
            bad = frame.copy()
            bad.paste(color, bounds)
            with self.assertRaisesRegex(RuntimeError, "portrait"):
                KMS.validate_portrait_viewer(bad, "x11rb", [752, 564])

    def test_live_viewer_needs_one_window_and_exact_press_release_pairs_across_transforms(self):
        data = {}
        points = [[219, 345], [1138, 783], [283, 400], [755, 248], [219, 345]]
        events = [[edge, *p] for p in points for edge in (1, 0)]
        data["xcb_clicks"] = events
        for stage, scale in [("flat", 1), ("fractional", 1.25), ("double", 2),
                             ("upright", 1.25), ("restored", 1)]:
            w, h = KMS.PRIMARY[::-1] if stage == "upright" else KMS.PRIMARY
            output = dict(scale=scale, geometry=dict(width=w, height=h))
            viewer = dict(name="Control · Grabbed", id=3, x=5, y=5, w=w-16, h=h-16)
            data[f"xcb_{stage}_output"] = dict(wayland_status=dict(outputs=[output]))
            data[f"xcb_{stage}_control"] = dict(data=[viewer])
        self.assertEqual(KMS.validate_live_viewer_control(data.__getitem__, "xcb"), points)
        for clicks in (events[:-1], events + events[-2:], events[:6] + events[:2] + events[8:],
                       events[:-1] + [[1, *points[-1]]]):
            with self.assertRaises(RuntimeError):
                KMS.validate_live_viewer_control((data | dict(xcb_clicks=clicks)).__getitem__, "xcb")
        for key, value in [("xcb_double_output", data["xcb_flat_output"]),
                           ("xcb_restored_control", dict(data=[viewer | dict(id=4)])),
                           ("xcb_upright_control", data["xcb_flat_control"])]:
            with self.assertRaises(RuntimeError):
                KMS.validate_live_viewer_control((data | {key: value}).__getitem__, "xcb")

    def test_native_follow_checks_each_backend_and_native_window_size(self):
        data = {}
        for name in ("x11rb", "xcb"):
            data[name + "_explicit"] = [612, 422]
            data[name + "_denied"] = [612, 422]
            frame = dict(sequence=0, geometry_epoch=2, encoded_dimensions=[1002, 752],
                         source_dimensions=[1280, 960])
            data[name + "_auto"] = dict(acked=1, first_frame=frame, last_frame=frame)
            data[name + "_auto_viewer"] = dict(data=[dict(w=1008, h=752, name="View only")])
            portrait = frame | dict(encoded_dimensions=[752, 564])
            data[name + "_portrait"] = dict(acked=1, first_frame=portrait, last_frame=portrait)
            data[name + "_portrait_viewer"] = dict(data=[dict(w=752, h=1008, name="View only")])
            for step, scale in (("auto", 1), ("auto125", 1.25), ("auto200", 2),
                                ("portrait", 1), ("portrait150", 1.5)):
                base = "portrait" if step.startswith("portrait") else "auto"
                w, h = KMS.PRIMARY[::-1] if base == "portrait" else KMS.PRIMARY
                key = f"{name}_{step}"
                data[key + "_output"] = {"wayland_status": {"outputs": [
                    dict(scale=scale, geometry=dict(width=w, height=h))]}}
                if scale > 1:
                    data[key] = data[f"{name}_{base}"] | dict(last_presentation_path="wayland-shm-viewport")
                    data[key + "_viewer"] = data[f"{name}_{base}_viewer"]
            for step, w, h in (("initial", 1008, 752), ("resized", 870, 668)):
                data[f"{name}_{step}"] = [w, h]
                data[f"{name}_{step}_viewer"] = {"data": [{"w": w, "h": h, "name": "View only"}]}
        self.assertEqual(set(KMS.validate_remote_resize(data.__getitem__)), {"x11rb", "xcb"})
        for key, bad in [("x11rb_auto125_output", data["x11rb_auto_output"]),
                         ("xcb_auto200", data["xcb_auto"]),
                         ("xcb_portrait150", data["xcb_auto125"]),
                         ("x11rb_portrait150_viewer", data["x11rb_auto_viewer"])]:
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_resize((data | {key: bad}).__getitem__)
        for name in ("x11rb", "xcb"):
            auto = data[name + "_auto"]
            first = auto["first_frame"]
            for bad in [dict(first_frame=first | dict(encoded_dimensions=[800, 600])),
                        dict(first_frame=first | dict(sequence=1)), dict(first_frame=None),
                        dict(last_frame=first | dict(geometry_epoch=3)), dict(acked=0)]:
                with self.subTest(name=name, bad=bad), self.assertRaisesRegex(RuntimeError, "first frame"):
                    KMS.validate_remote_resize((data | {name + "_auto": auto | bad}).__getitem__)
            landscape = {name + "_portrait": auto, name + "_portrait_viewer": data[name + "_auto_viewer"]}
            with self.assertRaisesRegex(RuntimeError, "orientation"):
                KMS.validate_remote_resize((data | landscape).__getitem__)
            with self.assertRaisesRegex(RuntimeError, "first frame"):
                KMS.validate_remote_resize((data | {name + "_portrait": auto}).__getitem__)
            for key in ("initial", "denied", "resized"):
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_resize((data | {f"{name}_{key}": [301, 200]}).__getitem__)
            no_drag = data.copy()
            for suffix in ("", "_viewer"):
                no_drag[f"{name}_resized{suffix}"] = data[f"{name}_initial{suffix}"]
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_resize(no_drag.__getitem__)

    def test_approval_stays_on_the_local_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            fallback = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
            fallback.save(path / "remote_prompt_unplugged.png")
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_prompt(path, "unplugged")
            bounds = [212, 12, 812, 256]
            fallback.paste("white", bounds)
            fallback.save(path / "remote_prompt_unplugged.png")
            self.assertEqual(KMS.validate_remote_prompt(path, "unplugged"), bounds)
            for side, suffix, size in (("left", "", KMS.PRIMARY), ("right", "-second", KMS.SECONDARY)):
                first = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
                second = KMS.Image.new("RGB", KMS.SECONDARY, KMS.BACKGROUND)
                def save():
                    first.save(path / f"remote_prompt_{side}.png")
                    second.save(path / f"remote_prompt_{side}-second.png")
                save()
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_prompt(path, side)
                x = size[0] // 2
                bounds = [x - 150, 12, x + 150, 162]
                card, other = (second, first) if suffix else (first, second)
                card.paste("white", bounds)
                save()
                self.assertEqual(KMS.validate_remote_prompt(path, side), bounds)
                other.paste("white", (0, 12, 24, 162))
                save()
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_prompt(path, side)

    def test_desktop_share_requires_separate_full_prompt_and_stop_strip(self):
        stats = dict(input_mode="x11-keyboard-pointer", acked=1, drawn=1,
                     first_frame=dict(source_dimensions=list(KMS.PRIMARY)))
        prompt = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
        prompt.paste("white", (216, 12, 808, 298))
        with self.assertRaises(RuntimeError):
            KMS.validate_desktop_share(prompt, stats)
        misplaced = prompt.copy()
        misplaced.paste("white", (110, 282, 882, 406))
        with self.assertRaises(RuntimeError):
            KMS.validate_desktop_share(misplaced, stats)
        prompt.paste("white", (220, 564, 992, 688))
        self.assertEqual(KMS.validate_desktop_share(prompt, stats)["frames"], 1)
        unscaled = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
        unscaled.paste("white", (364, 12, 660, 162))
        unscaled.paste("white", (220, 564, 992, 688))
        with self.assertRaises(RuntimeError):
            KMS.validate_desktop_share(unscaled, stats)
        for bad in (dict(acked=0), dict(drawn=0), dict(input_mode="view-only"),
                    dict(first_frame=dict(source_dimensions=[512, 384]))):
            with self.assertRaises(RuntimeError):
                KMS.validate_desktop_share(prompt, stats | bad)
        for box, color in (((622, 40, 1008, 102), "white"), ((216, 232, 808, 298), KMS.BLUE)):
            broken = prompt.copy()
            broken.paste(color, box)
            with self.assertRaises(RuntimeError):
                KMS.validate_desktop_share(broken, stats)

    def test_remote_hub_requires_filter_and_no_fade_after_close(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for suffix, color in (("", "white"), ("_search", "black"), ("_closed", KMS.BLUE)):
                KMS.Image.new("RGB", (1024, 768), color).save(root / f"remote_hub{suffix}.png")
            self.assertTrue(KMS.validate_remote_hub(root)["retired"])
            for suffix, color in (("_closed", (35, 34, 239)), ("_search", "white")):
                path = root / f"remote_hub{suffix}.png"
                before = path.read_bytes()
                KMS.Image.new("RGB", (1024, 768), color).save(path)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_hub(root)
                path.write_bytes(before)

    def test_idle_desktop_counts_real_readbacks_and_wakes_on_damage(self):
        def check(counts, green=(32, 239, 32)):
            data = {"idle_green": [green], "idle_blue": [KMS.BLUE]}
            for k, n in zip(("before", "after", "pointer", "restored"), counts):
                data["idle_" + k] = dict(success=True, data=dict(image_copy_fulfilled_total=n))
            return KMS.validate_desktop_readback(data.__getitem__)
        self.assertEqual(check((30, 32, 33, 36))["static_readbacks"], 2)
        for counts in ((30, 30, 31, 35), (30, 99, 100, 102), (30, 32, 86, 88),
                       (30, 32, 33, 34), (30, 32, 31, 35)):
            with self.assertRaises(RuntimeError):
                check(counts)
        with self.assertRaises(RuntimeError):
            check((30, 32, 33, 36), KMS.BLUE)

    def test_native_desktop_cursor_checks_timing_hotspot_and_restored_background(self):
        data = {"native_cursor_counts": [60, 4]}
        for name, hot in (("start", [0]), ("back", [1]), ("hide", []),
                          ("to_lower", [3, 5, 7]), ("motion", [4])):
            data["view_" + name] = [(255, 0, 255) if i in hot else KMS.BLUE for i in range(9)]
        self.assertTrue(KMS.validate_host_cursor(data.__getitem__)["offset"])
        for key, i in (("back", 0), ("hide", 1), ("to_lower", 6), ("to_lower", 7), ("motion", 4)):
            colors = data["view_" + key]
            before = colors[i]
            colors[i] = KMS.BLUE if before != KMS.BLUE else (255, 0, 255)
            with self.assertRaises(RuntimeError):
                KMS.validate_host_cursor(data.__getitem__)
            colors[i] = before
        data["native_cursor_counts"] = [0, 3]
        with self.assertRaises(RuntimeError):
            KMS.validate_host_cursor(data.__getitem__)

    def test_independent_cursor_needs_motion_shapes_no_trails_and_fewer_frames(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            counts = root / "cursor_counts.json"
            counts.write_text("[15,3]")
            for name, point in (("initial", (260, 194)), ("moved", (761, 570)),
                                ("after", (620, 354)), ("shape", (506, 190))):
                img = KMS.Image.new("RGB", (1024, 768), (239, 32, 32))
                x, y = point
                width = 10 if name == "shape" else 15
                img.paste("white", (x - 5, y, x - 5 + width, y + 4))
                img.save(root / f"cursor_{name}.png")
            hidden = root / "cursor_hidden.png"
            KMS.Image.new("RGB", img.size, (239, 32, 32)).save(hidden)
            (root / "cursor_return.png").write_bytes((root / "cursor_initial.png").read_bytes())
            self.assertEqual(KMS.validate_remote_cursor(root)["cursor_intervals"], 15)
            for bad in ("[15,16]", "[0,3]", "[12,0]"):
                counts.write_text(bad)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_cursor(root)
            counts.write_text("[15,3]")
            empty = hidden.read_bytes()
            img.save(hidden)
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_cursor(root)
            hidden.write_bytes(empty)
            img.paste("white", (501, 190, 516, 194))
            img.save(root / "cursor_shape.png")
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_cursor(root)
            img.paste("white", (260, 194, 266, 200))
            img.save(root / "cursor_shape.png")
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_cursor(root)
            (root / "cursor_shape.png").write_bytes((root / "cursor_initial.png").read_bytes())
            with self.assertRaises(RuntimeError):
                KMS.validate_remote_cursor(root)

    @staticmethod
    def remote_edges(kind, code):
        return [[kind, "1", "2", str(code), "Value(" + edge + ")"] for edge in ("Pressed", "Released")]

    def test_remote_requires_real_keys_scroll_phone_commit_and_local_escape(self):
        pair = self.remote_edges
        events = (pair("key", 30) + pair("key", 48) + pair("button", 272) + pair("button", 273)
                  + [["motion", "640", "480"], ["motion", "768", "576"],
                     ["axis", "VerticalScroll", "15"], ["axis", "HorizontalScroll", "-15"]])
        phone = pair("button", 272) + pair("key", 30) + [["phone_text"]]
        reverse = [[kind + edge, str(code)] for kind, code in
                   [("Button", 1), ("Key", 38), ("Button", 5), ("Button", 1), ("Key", 54)]
                   for edge in ("Press", "Release")]
        edge = reverse[:4] + reverse[:2] + [
            ["ButtonPress", "1"], ["KeyPress", "40"], ["KeyRelease", "40"], ["ButtonRelease", "1"],
        ] + reverse[-2:]
        drop = [["start"], ["target_ready"], ["drop_at", "647", "485"], ["drop_received"]]
        returned = drop[:2] + [["drop_at", "1120", "412"]] + drop[3:]
        data = dict(remote_pixel=KMS.BLUE, remote_events=events, phone_events=phone, reverse_events=reverse,
                    edge_events=edge, drop_events=drop, x_drop_events=returned, ssh_events=pair("key", 30),
                    ssh_view_pixel=KMS.BLUE, ssh_control_pixel=KMS.BLUE)
        self.assertTrue(KMS.validate_remote(data.__getitem__)["phone"]["unicode"])
        for key, bad in [("remote_pixel", KMS.BACKGROUND), ("remote_events", events[:-1]),
                         ("remote_events", events + pair("key", 88)), ("remote_events", events[1:]),
                         ("phone_events", phone[:-1]), ("phone_events", phone + [["phone_text"]]),
                         ("reverse_events", reverse[:-1]), ("reverse_events", reverse + [["KeyPress", "56"]]),
                         ("reverse_events", reverse + [["KeyPress", "96"]]),
                         ("ssh_events", []), ("ssh_events", pair("key", 30) * 2),
                         ("ssh_events", pair("key", 30) + pair("key", 88)),
                         ("ssh_events", pair("key", 1) + pair("key", 30)),
                         ("ssh_view_pixel", KMS.BACKGROUND), ("ssh_control_pixel", KMS.BACKGROUND),
                         ("edge_events", edge + [["KeyPress", "50"]]),
                         ("x_drop_events", returned[:-1]), ("x_drop_events", drop),
                         ("x_drop_events", returned * 2),
                         ("drop_events", drop[:-1]), ("drop_events", drop + drop[2:]),
                         ("drop_events", drop[:2] + [["drop_at", "300", "485"]] + drop[3:]),
                         ("edge_events", edge[:-2]),
                         ("edge_events", edge[:7] + [edge[9]] + edge[7:9] + edge[10:])]:
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                KMS.validate_remote((data | {key: bad}).__getitem__)

    @staticmethod
    def mixed_outputs(scale=1.25):
        return dict(wayland_status=dict(outputs=[
            dict(name="Virtual-1", scale=scale, geometry=dict(x=0, y=0, width=1024, height=768)),
            dict(name="Virtual-2", scale=1, geometry=dict(x=1024, y=0, width=1280, height=768))]))

    def test_mixed_damage_rejects_full_reloads_frozen_outputs_and_old_video(self):
        def stats(total):
            return [dict(readback_bytes=total, stages=dict(readback_ms=dict(observations=4)))]
        def copies(n):
            return dict(data=dict(image_copy_fulfilled_total=n))
        full = 4 * 2304 * 768 * 4
        data = dict(mixed_right_magenta=[239, 32, 239], mixed_before=KMS.BLUE,
                    mixed_left_green=[33, 255, 32], mixed_right_still=[197, 46, 199],
                    mixed_right_red=[238, 32, 32], mixed_left_still=[71, 236, 74],
                    mixed_left_blue=KMS.BLUE, mixed_right_restored=KMS.BACKGROUND,
                    mixed_frames=stats(full - 1280 * 768 * 4),
                    mixed_idle=copies(26), mixed_periodic=copies(28))
        self.assertEqual(KMS.validate_mixed_damage(data.__getitem__)["full_bytes"], full)
        for key, bad in [("mixed_frames", stats(full)), ("mixed_frames", stats(1)),
                         ("mixed_periodic", copies(27)), ("mixed_left_green", [32, 223, 32]),
                         ("mixed_right_still", KMS.BACKGROUND), ("mixed_left_still", KMS.BLUE),
                         ("mixed_right_red", data["mixed_right_magenta"]),
                         ("mixed_right_restored", data["mixed_right_red"])]:
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                KMS.validate_mixed_damage((data | {key: bad}).__getitem__)

    def test_remote_dual_requires_both_sides_of_the_canvas_and_region_origin(self):
        dimmed = (35, 36, 188)
        data = dict(remote_first=KMS.BLUE, remote_second=KMS.BACKGROUND, remote_whole_left=dimmed,
                    remote_cycle_outputs=self.mixed_outputs(2),
                    remote_whole_right=KMS.BACKGROUND, remote_return=dimmed, remote_region=KMS.BLUE)
        for name, x, y in [("return", 512, 384), ("region", 560, 380)]:
            data[f"remote_{name}_events"] = [["motion", str(x), str(y)]] + self.remote_edges("button", 272)
        self.assertTrue(KMS.validate_remote_dual(data.__getitem__, dimmed)["region"])
        for key, bad in [("remote_whole_right", dimmed), ("remote_whole_left", KMS.BACKGROUND),
                         ("remote_cycle_outputs", self.mixed_outputs(1)),
                         ("remote_region_events", data["remote_return_events"]),
                         ("remote_return_events", data["remote_return_events"][:-1])]:
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                KMS.validate_remote_dual((data | {key: bad}).__getitem__, dimmed)

    def test_scaled_desktop_matches_local_seat_and_scanout(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            path = dest / "remote_scaled_200_unplugged.png"
            frame = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
            frame.paste("magenta", (704, 576, 716, 597))
            frame.save(path)
            click = self.remote_edges("button", 272)
            events = [["motion", "704", "576"]] + click
            stats = dict(source_dimensions=list(KMS.PRIMARY), drawn_acks=1)
            data = dict(remote_scaled_200=KMS.BLUE, remote_scaled_200_events=events,
                        remote_local_200_events=[["motion", "704", "576"]], remote_scaled_200_frame=stats)

            def check(**changes):
                return KMS.validate_scaled_desktop((data | changes).__getitem__, dest, 200)

            self.assertEqual(check()["remote"], (704, 576))
            for bad in [dict(remote_scaled_200_events=[["motion", "352", "287"]] + click),
                        dict(remote_scaled_200_events=events[:-1]), dict(remote_scaled_200_events=click),
                        dict(remote_local_200_events=[]), dict(remote_scaled_200=KMS.BACKGROUND),
                        dict(remote_scaled_200_frame=stats | dict(drawn_acks=0)),
                        dict(remote_scaled_200_frame=stats | dict(source_dimensions=[512, 384]))]:
                with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                    check(**bad)
            KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE).save(path)
            with self.assertRaisesRegex(RuntimeError, "missing cursor"):
                check()

    def test_scaled_capture_waits_for_click_scanout_and_preserves_a_stale_timeout(self):
        before = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
        before.paste("white", (559, 379, 571, 400))
        after = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
        after.paste("white", (704, 576, 716, 597))
        for ratio in (125, 200):
            for timeout in (False, True):
                with self.subTest(ratio=ratio, timeout=timeout), tempfile.TemporaryDirectory() as tmp:
                    console = object.__new__(KMS.Console)
                    console.out = Path(tmp)
                    console.multi_gpu = False
                    key = f"remote_scaled_{ratio}"
                    data = {
                        key: KMS.BLUE,
                        key + "_events": [["motion", "704", "576"]] + self.remote_edges("button", 272),
                        key + "_frame": dict(source_dimensions=list(KMS.PRIMARY), drawn_acks=1),
                        f"remote_local_{ratio}_events": [["motion", "704", "576"]],
                    }
                    for name, item in data.items():
                        KMS.save(console.out / (name + ".json"), item)
                    frames = iter((before, before if timeout else after))

                    def command(name, filename, **kwargs):
                        self.assertEqual(name, "screendump")
                        next(frames).save(filename)

                    console.command = command
                    with mock.patch.object(KMS, "time") as clock:
                        clock.monotonic.side_effect = (0, 0, 3 if timeout else .08)
                        console.capture(key + "_unplugged", 0)
                        clock.sleep.assert_called_once()
                    if timeout:
                        with self.assertRaisesRegex(RuntimeError, "missing cursor"):
                            KMS.validate_scaled_desktop(data.__getitem__, console.out, ratio)
                    else:
                        self.assertTrue(KMS.validate_scaled_desktop(data.__getitem__, console.out, ratio)["cursor"])

    def test_combined_desktop_rejects_an_artificial_gap_and_an_edge_clamped_click(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            first = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
            first.paste("magenta", (900, 672, 912, 693))
            first.save(path / "remote_mixed_cursor.png")
            KMS.Image.new("RGB", KMS.SECONDARY, KMS.BACKGROUND).save(path / "remote_mixed_cursor-second.png")
            buttons = self.remote_edges("button", 272)
            data = dict(remote_mixed=KMS.BLUE, remote_mixed_right=KMS.BACKGROUND,
                        remote_mixed_outputs=self.mixed_outputs(),
                        remote_mixed_frame=dict(source_dimensions=[2304, 768], drawn_acks=1),
                        remote_mixed_events=[["motion", "900", "672"]] + buttons)
            self.assertTrue(KMS.validate_mixed_desktop(data.__getitem__, path)["cursor"])
            for bad in [dict(remote_mixed=[0, 0, 0]), dict(remote_mixed_right=KMS.BLUE),
                        dict(remote_mixed_outputs=self.mixed_outputs(1)),
                        dict(remote_mixed_events=[["motion", "1023", "767"]] + buttons)]:
                with self.assertRaises(RuntimeError):
                    KMS.validate_mixed_desktop((data | bad).__getitem__, path)

    def test_portrait_share_requires_upright_fullscreen_pixels_and_bottom_row_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            image = path / "remote_portrait_unplugged.png"
            frame = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
            frame.paste("magenta", (896, 116, 917, 128))
            frame.save(image)
            buttons = self.remote_edges("button", 272)
            data = dict(remote_portrait_windows=dict(data=[dict(x=0, y=0, w=768, h=1024)]),
                        remote_portrait_frame=dict(source_dimensions=[768, 1024], drawn_acks=1),
                        remote_portrait=KMS.BLUE,
                        remote_portrait_events=[["motion", "640", "896"]] + buttons)
            self.assertTrue(KMS.validate_portrait_desktop(data.__getitem__, path)["cursor"])
            for bad in [dict(remote_portrait_events=[["motion", "854", "672"]] + buttons),
                        dict(remote_portrait_windows=dict(data=[dict(x=0, y=0, w=1024, h=768)]))]:
                with self.assertRaises(RuntimeError):
                    KMS.validate_portrait_desktop((data | bad).__getitem__, path)
            frame.paste("black", (768, 0, 1024, 768))
            frame.save(image)
            with self.assertRaisesRegex(RuntimeError, "missing cursor"):
                KMS.validate_portrait_desktop(data.__getitem__, path)

    def test_portrait_capture_waits_for_notice_and_keeps_timeout_evidence(self):
        clean = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
        clean.paste("magenta", (896, 116, 917, 128))
        notice = clean.copy()
        notice.paste("white", (12, 248, 112, 520))
        for timeout in (False, True):
            with self.subTest(timeout=timeout), tempfile.TemporaryDirectory() as tmp:
                console = object.__new__(KMS.Console)
                console.out = Path(tmp)
                console.multi_gpu = False
                frames = iter((notice, notice if timeout else clean))

                def command(name, filename, **kwargs):
                    self.assertEqual(name, "screendump")
                    next(frames).save(filename)

                console.command = command
                with mock.patch.object(KMS, "time") as clock:
                    clock.monotonic.side_effect = (0, 0, 3 if timeout else .08)
                    console.capture("remote_portrait_unplugged", 0)
                    clock.sleep.assert_called_once()
                with KMS.Image.open(console.out / "remote_portrait_unplugged.png") as frame:
                    if timeout:
                        with self.assertRaisesRegex(RuntimeError, "missing cursor"):
                            KMS.validate_portrait_scanout(frame)
                    else:
                        KMS.validate_portrait_scanout(frame)

    def test_pair_menu_capture_waits_for_the_popup_commit(self):
        with tempfile.TemporaryDirectory() as tmp:
            console = object.__new__(KMS.Console)
            console.out = Path(tmp)
            console.multi_gpu = False
            header = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
            header.paste("white", (340, 8, 685, 45))
            open_menu = header.copy()
            open_menu.paste("white", (340, 8, 685, 185))
            frames = iter((header, open_menu))

            def command(name, filename, **kwargs):
                self.assertEqual(name, "screendump")
                next(frames).save(filename)

            console.command = command
            console.capture("pair_menu", 0)
            with KMS.Image.open(console.out / "pair_menu.png") as frame:
                KMS.validate_pair_overlay(frame, "menu")

    def test_native_pair_requires_new_pixels_and_reacquired_control(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            (path / "viewer").mkdir()
            (path / "host").mkdir()
            events = self.remote_edges("button", 272) + [["axis", "VerticalScroll", "15"]]
            events += self.remote_edges("key", 30) + self.remote_edges("key", 46)
            trace = path / "host/pair_events.json"
            KMS.save(trace, events)
            deliveries = path / "host/drop_events.json"
            KMS.save(path / "host/drop_outputs.json", self.mixed_outputs())
            point = ["drop_at", "938", "396"]
            drops = [point, ["drop_received"], point, ["drop_cancelled"]]
            KMS.save(deliveries, drops)
            sent = path / "host/send_events.json"
            received = path / "viewer/received_events.json"
            attempts = [["drag_started"], ["drag_cancelled"]] * 3 + [
                ["drag_started"], ["drag_requested"], ["drag_cancelled"],
                ["drag_started"], ["drag_requested"], ["drag_finished"]]
            returned = [["drop_at", "277", "364"], ["drop_received"]]
            KMS.save(sent, attempts)
            KMS.save(received, returned)
            KMS.save(path / "viewer/drop_windows.json", dict(data=[dict(name="DragSource", w=551, h=724)]))
            KMS.Image.new("RGB", KMS.PRIMARY, "#20ef20").save(path / "viewer/pair_covered.png")
            for label in ("first", "revealed", "header", "menu_cursor", "menu_back", "menu_edge",
                          "dismissed", "second", "whole", "return", "menu_whole", "menu_return"):
                frame = KMS.Image.new("RGB", KMS.PRIMARY, KMS.BLUE)
                if label == "first":
                    frame.paste("magenta", (177, 270, 201, 288))
                if label in ("revealed", "header", "menu_cursor"):
                    frame.paste("magenta", (173, 271, 197, 289))
                if label in ("menu_back", "dismissed"):
                    frame.paste("magenta", (226, 313, 250, 331))
                if label in ("header", "menu_cursor", "menu_back", "menu_edge"):
                    frame.paste("white", (340, 8, 685, 45 if label == "header" else 185))
                if label in ("second", "whole", "menu_whole"):
                    frame.paste(KMS.BACKGROUND, (0 if label == "second" else 512, 0, 1024, 768))
                frame.save(path / f"viewer/pair_{label}.png")
            panel = frame.copy()
            panel.paste("white", (340, 8, 685, 185))
            panel.save(path / "viewer/pair_menu.png")
            viewport = path / "viewer/pair_viewport.json"
            stats = dict(last_presentation_path="wayland-shm-viewport", drawn=2, acked=2,
                         last_frame=dict(encoded_dimensions=[512, 384], source_dimensions=list(KMS.PRIMARY)))
            for bad in [dict(acked=0), dict(drawn=0), dict(last_presentation_path="rgb"),
                        dict(last_frame=None), dict(last_frame=stats["last_frame"] | dict(encoded_dimensions=[1024, 768]))]:
                KMS.save(viewport, stats | bad)
                with self.subTest(stats=bad), self.assertRaisesRegex(RuntimeError, "viewport"):
                    KMS.validate_remote_pair(path)
            KMS.save(viewport, stats)
            for percent, width, height, output in ((125, 450, 233, 2), (200, 720, 372, 1)):
                scaled = frame.copy()
                left = (KMS.PRIMARY[0] - width) // 2
                scaled.paste("white", (left, 10, left + width, height + 5))
                scaled.save(path / f"viewer/pair_zoom_{percent}.png")
                window = {"class": "jwm-remote-desktop", "name": f"Virtual-{output} · Click to control"}
                KMS.save(path / f"viewer/pair_zoom_{percent}_choice.json", dict(data=[window]))
            result = KMS.validate_remote_pair(path)
            self.assertEqual(result["switches"], 6)
            self.assertEqual(result["display_menu"]["scaled_choices"], {"125": 2, "200": 1})
            for percent in (125, 200):
                image = path / f"viewer/pair_zoom_{percent}.png"
                before = image.read_bytes()
                panel.save(image)
                with self.assertRaisesRegex(RuntimeError, "mis-scaled display menu"):
                    KMS.validate_remote_pair(path)
                image.write_bytes(before)
                choice = path / f"viewer/pair_zoom_{percent}_choice.json"
                before = choice.read_bytes()
                other = 200 if percent == 125 else 125
                choice.write_bytes((path / f"viewer/pair_zoom_{other}_choice.json").read_bytes())
                with self.assertRaisesRegex(RuntimeError, "wrong display selected"):
                    KMS.validate_remote_pair(path)
                choice.write_bytes(before)
            for label in ("revealed", "header", "menu_cursor", "menu_edge", "menu_back", "second"):
                image = path / f"viewer/pair_{label}.png"
                before = image.read_bytes()
                with KMS.Image.open(image) as source:
                    bad = source.copy()
                if label in ("header", "menu_cursor", "menu_back"):
                    bad.paste(KMS.BLUE, (165, 260, 265, 355))
                else:
                    bad.paste("magenta", (105, 171, 129, 189))
                bad.save(image)
                with self.assertRaisesRegex(RuntimeError, "native cursor"):
                    KMS.validate_remote_pair(path)
                image.write_bytes(before)
            for bad in [attempts[:-1], [["drag_requested"]] + attempts, attempts[2:]]:
                KMS.save(sent, bad)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_pair(path)
            KMS.save(sent, attempts)
            for bad in [returned[:-1], returned * 2, [["drop_at", "39", "364"], ["drop_received"]]]:
                KMS.save(received, bad)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_pair(path)
            KMS.save(received, returned)
            for bad in [drops[:-1], drops[:-1] + [["drop_received"]],
                        [["drop_at", "1023", "396"]] + drops[1:],
                        drops[:2] + [["drop_at", "738", "496"]] + drops[3:],
                        [["drop_at", "23", "315"]] + drops[1:]]:
                KMS.save(deliveries, bad)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_pair(path)
            KMS.save(deliveries, drops)
            for bad in [events[:-2], events[1:], events + self.remote_edges("key", 88),
                        events + self.remote_edges("key", 1),
                        events + self.remote_edges("key", 48),
                        events + self.remote_edges("key", 28), events + [["motion", "512", "15"]]]:
                KMS.save(trace, bad)
                with self.assertRaises(RuntimeError):
                    KMS.validate_remote_pair(path)
            KMS.save(trace, events)
            frame.save(path / "viewer/pair_menu.png")
            with self.assertRaisesRegex(RuntimeError, "menu not drawn"):
                KMS.validate_remote_pair(path)
            panel.save(path / "viewer/pair_menu.png")
            frame.save(path / "viewer/pair_whole.png")
            with self.assertRaisesRegex(RuntimeError, "missing second screen"):
                KMS.validate_remote_pair(path)

    def test_switching_requires_the_same_clients_and_every_focus_commit(self):
        data = dict(switch_open=dict(success=True, data=dict(window_switcher=True)))
        for label, focus in (("focus_before", 2), ("focus_wheel", 1),
                             ("focus_alt", 2), ("focus_reverse", 3)):
            data[label] = dict(success=True, data=[dict(id=i, is_focused=i == focus) for i in (1, 2, 3)])
        self.assertEqual(KMS.validate_switching(data.__getitem__)["focused_windows"], [2, 1, 2, 3])
        for label in ("focus_wheel", "focus_alt", "focus_reverse"):
            saved = data[label]
            data[label] = data["focus_before"] if label == "focus_wheel" else data["focus_wheel"]
            with self.assertRaisesRegex(RuntimeError, "did not move focus"):
                KMS.validate_switching(data.__getitem__)
            data[label] = saved
        data["focus_alt"]["data"][0]["id"] = 4
        with self.assertRaisesRegex(RuntimeError, "three live clients"):
            KMS.validate_switching(data.__getitem__)

    def test_keyboard_requires_visible_actions_and_balanced_client_delivery(self):
        data = {label: dict(success=True, data=dict(overview=active)) for label, active in (
            ("overview_open", True), ("overview_cancelled", False),
            ("chord_open", True), ("chord_confirmed", False))}
        edges = [45, -45, 29, 56, -56, -29, 48, -48]

        def check(codes):
            data["keyboard_events"] = [
                ["key", str(i), str(i), str(abs(code)), "Value(Pressed)" if code > 0 else "Value(Released)"]
                for i, code in enumerate(codes)]
            return KMS.validate_keyboard(data.__getitem__)

        self.assertEqual(check(edges)["client_edges"], 8)
        data["keyboard_events"].append(["button", "11", "13", "272", "Value(Pressed)"])
        with self.assertRaisesRegex(RuntimeError, "click through the overview"):
            KMS.validate_keyboard(data.__getitem__)
        for broken in (edges[:-2], edges[:4] + edges[5:], edges[:-2] + [-1] + edges[-2:],
                       edges[:-2] + [30, -30] + edges[-2:]):
            with self.assertRaises(RuntimeError):
                check(broken)
        data["chord_open"]["data"]["overview"] = False
        with self.assertRaisesRegex(RuntimeError, "chord_open"):
            check(edges)

    def test_drag_requires_policy_client_and_button_evidence(self):
        def window(x, y, w, h):
            rect = dict(x=x, y=y, w=w, h=h)
            return dict(success=True, data=[dict(id=1, name="JwmDrag", is_floating=True,
                                                 is_focused=True, is_drag_floating=False,
                                                 float_rect=rect, **rect)])

        events = [["commit", "870", "668"],
                  ["button", "2", "3", "272", "Value(Pressed)"],
                  ["button", "3", "4", "272", "Value(Released)"]]
        data = dict(drag_before=window(5, 5, 1008, 752), drag_resized=window(143, 89, 870, 668),
                    drag_moved=window(50, 24, 870, 668), drag_events=events)
        self.assertEqual(KMS.validate_drag(data.__getitem__)["moved"]["x"], 50)
        for broken in (dict(drag_moved=data["drag_resized"]), dict(drag_events=events[:-1]),
                       dict(drag_events=events[1:]), dict(drag_events=events + events[1:]),
                       dict(drag_resized=window(143, 89, 880, 668)),
                       dict(drag_moved=window(50, 24, 870, 681))):
            with self.assertRaises(RuntimeError):
                KMS.validate_drag(dict(data, **broken).__getitem__)

    def test_pointer_requires_a_fresh_sample_with_the_wayland_clock(self):
        before = dict(input_latency_measurement="wayland_pointer_to_render_end",
                      input_latency_samples=1)
        after = dict(before, input_latency_samples=3, input_latency_p50_ms=2,
                     input_latency_p95_ms=4, input_latency_p99_ms=5)
        self.assertEqual(KMS.validate_pointer_timing(before, after)["samples"], 3)
        for invalid in (dict(input_latency_samples=1), dict(input_latency_p99_ms=3),
                        dict(input_latency_measurement="x11_pointer_to_swap_return"),
                        dict(input_latency_p50_ms=float("nan"))):
            with self.assertRaises(RuntimeError):
                KMS.validate_pointer_timing(before, dict(after, **invalid))

    def test_panel_requires_matching_policy_and_kms_positions_after_cancel(self):
        data = {}
        rates = [74993, 59870]
        for phase, xy in [("swapped", [(1280, 0), (0, 0)]),
                          ("restored", [(0, 0), (1024, 0)]),
                          ("vertical", [(0, 768), (0, 0)]),
                          ("cancelled", [(0, 768), (0, 0)])]:
            heads, monitors = [], []
            for i, (x, y) in enumerate(xy):
                name = f"Virtual-{i + 1}"
                w, h = [KMS.PRIMARY, KMS.SECONDARY][i]
                heads.append(dict(name=name, scale=1.0, refresh_mhz=rates[i],
                                  geometry=dict(x=x, y=y, width=w, height=h)))
                monitors.append(dict(name=name, x=x, y=y, w=w, h=h))
            data["panel_" + phase] = dict(wayland_status=dict(outputs=heads))
            data["monitors_" + phase] = dict(data=monitors[::-1])
        result = KMS.validate_panel_layout(data.__getitem__, rates)
        self.assertEqual(result["cancelled"], result["vertical"])
        data["monitors_cancelled"]["data"][1]["y"] = 0
        with self.assertRaisesRegex(RuntimeError, "cancelled inconsistent geometry"):
            KMS.validate_panel_layout(data.__getitem__, rates)


class HotplugTests(unittest.TestCase):
    def setUp(self):
        self.data = dict(small=snapshot(100, 8, 1, 2), unplugged=snapshot(100, 9, 1),
                         plugged=snapshot(100, 11, 1, 3), reset=snapshot(100, 12, 1, 3))

    def test_retains_primary_and_replaces_secondary(self):
        self.data["reset"]["presentation_timing"]["outputs"].reverse()
        result = KMS.validate_hotplug(self.data)
        self.assertEqual(result["primary_completed"], [8, 9, 11, 12])

    def test_policy_can_hide_stale_scanout(self):
        self.data["unplugged"]["presentation_timing"] = snapshot(100, 9, 1, 2)["presentation_timing"]
        with self.assertRaisesRegex(RuntimeError, "heads disagree"):
            KMS.validate_hotplug(self.data)

    def test_old_output_cannot_be_resurrected(self):
        self.data["plugged"] = snapshot(100, 10, 1, 2)
        with self.assertRaisesRegex(RuntimeError, "retired output"):
            KMS.validate_hotplug(self.data)

    def test_a_restarted_or_stalled_primary_fails(self):
        for bad in (snapshot(101, 9, 1), snapshot(100, 9, 4), snapshot(100, 8, 1)):
            self.data["unplugged"] = bad
            with self.assertRaises(RuntimeError):
                KMS.validate_hotplug(self.data)

    def test_refresh_must_agree_with_the_active_mode(self):
        self.data["plugged"]["outputs"][1]["refresh_mhz"] = 74998
        with self.assertRaisesRegex(RuntimeError, "mode timing"):
            KMS.validate_hotplug(self.data)

    def test_replug_restores_the_saved_mode_before_the_next_request(self):
        plugged = self.data["plugged"]
        plugged["outputs"][1]["refresh_mhz"] = 74998
        plugged["presentation_timing"]["outputs"][1]["refresh_interval_ms"] = 1e6 / 74998
        with self.assertRaisesRegex(RuntimeError, "saved secondary refresh"):
            KMS.validate_hotplug(self.data)


class RecoveryPixelTests(unittest.TestCase):
    def test_each_topology_captures_the_correct_device_and_head(self):
        calls = []

        def capture(name, filename, device, head):
            calls.append((name, device, head))
            KMS.Image.new("RGB", (2, 2)).save(filename)

        with tempfile.TemporaryDirectory() as tmp:
            console = KMS.Console.__new__(KMS.Console)
            console.command = capture
            console.out = Path(tmp)
            for dual, multi_gpu, targets in [
                (False, False, [("gpu", 0)]),
                (True, False, [("gpu", 0), ("gpu", 1)]),
                (True, True, [("gpu", 0), ("aux", 0)]),
            ]:
                calls.clear()
                console.dual, console.multi_gpu = dual, multi_gpu
                console.step("initial")
                self.assertEqual(calls, [("screendump", *target) for target in targets])
            console = KMS.TripleConsole.__new__(KMS.TripleConsole)
            console.command, console.out, console.multi_gpu = capture, Path(tmp), True
            for label, devices in [("middle", ["gpu", "aux", "vga"]), ("pair_right", ["gpu", "vga"])]:
                calls.clear()
                console.step(label)
                self.assertEqual(calls, [("screendump", device, 0) for device in devices])

    def test_wake_requires_real_pixels_on_both_virtual_consoles(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for label in ("arranged", "pre_vt", "post_vt", "awakened"):
                secondary = (1280, 720) if label == "arranged" else KMS.SECONDARY
                for suffix, size in (("", KMS.PRIMARY), ("-second", secondary)):
                    frame = KMS.Image.new("RGB", size, KMS.BACKGROUND)
                    if not suffix:
                        frame.putpixel((120, 100), (255, 255, 255))
                    frame.save(out / (label + suffix + ".png"))
            KMS.validate_recovery_pixels(out)
            for suffix, size in (("", KMS.PRIMARY), ("-second", KMS.SECONDARY)):
                dest = out / ("awakened" + suffix + ".png")
                KMS.Image.new("RGB", size).save(dest)
                with self.assertRaisesRegex(RuntimeError, "desktop"):
                    KMS.validate_recovery_pixels(out)
                KMS.Image.new("RGB", size, KMS.BACKGROUND).save(dest)
            (out / "post_vt-second.png").write_bytes((out / "arranged-second.png").read_bytes())
            with self.assertRaisesRegex(RuntimeError, "post_vt-second size"):
                KMS.validate_recovery_pixels(out)

    def test_prime_cursor_crossings_must_update_both_devices(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for label in ("initial", "arranged", "pre_vt", "post_vt", "awakened", "reattached", "lower", "upper"):
                aux = KMS.PRIMARY if label in ("initial", "arranged") else KMS.SECONDARY
                for suffix, size in (("", KMS.PRIMARY), ("-second", aux)):
                    frame = KMS.Image.new("RGB", size, KMS.BACKGROUND)
                    if (label, suffix) == ("lower", "-second"):
                        frame.paste("white", (500, 472, 512, 493))
                    elif (label, suffix) == ("upper", ""):
                        frame.paste("white", (128, 640, 140, 661))
                    frame.save(out / (label + suffix + ".png"))
            KMS.validate_recovery_pixels(out, prime=True)
            (out / "upper-second.png").write_bytes((out / "lower-second.png").read_bytes())
            with self.assertRaisesRegex(RuntimeError, "stale cursor"):
                KMS.validate_recovery_pixels(out, prime=True)
            (out / "lower-second.png").write_bytes((out / "reattached-second.png").read_bytes())
            with self.assertRaisesRegex(RuntimeError, "missing cursor"):
                KMS.validate_recovery_pixels(out, prime=True)


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.make_snapshots()

    def make_snapshots(self, multi_gpu=False, prime=False):
        self.data = {}
        multi_gpu = multi_gpu or prime
        secondary_name = "card1-Virtual-2" if multi_gpu else "Virtual-2"
        if prime:
            secondary_name = "card1-VGA-1"
            self.data["rejected_aux_vrr"] = dict(
                success=False, error=f"set_vrr: {secondary_name}: VRR is unsupported on this output")
        if multi_gpu:
            self.data["connectors"] = ["card0-Virtual-1", secondary_name]
        self.data["rejected_vrr"] = dict(
            success=False, error="set_vrr: Virtual-1: VRR is unsupported on this output")
        for label, state in (
            ("initial", snapshot(100, 1, 1, 2)), ("arranged", snapshot(100, 2, 1, 2)),
            ("unplugged", snapshot(100, 4, 1)), ("replugged", snapshot(100, 5, 1, 9)),
            ("pre_vt", snapshot(100, 6, 1, 2 if multi_gpu else 9)),
            ("post_vt", snapshot(200, 2, 17, 18)), ("final_vt", snapshot(200, 3, 17, 18)),
            ("blanked", snapshot(200, 4, 17, 20)), ("dark_motion", snapshot(200, 5, 17, 20)),
            ("awakened", snapshot(200, 5, 17, 23)),
            ("detached", snapshot(200, 6, 17)), ("detached_motion", snapshot(200, 7, 17)),
            ("reattached", snapshot(200, 8, 17, 26)),
            ("lower", snapshot(200, 9, 17, 26)), ("upper", snapshot(200, 10, 17, 26)),
        ):
            monitors, vrr, delivery = [], [], []
            state["presentation_timing"]["mixed_refresh_enabled"] = True
            preferred = label in ("initial", "arranged", "replugged")
            for i, head in enumerate(state["outputs"]):
                x, y, scale = (0, 0, 1.0)
                if i:
                    x, y, scale = (1024, 0, 1.0) if label == "initial" else (0, 768, 1.25)
                    row = state["presentation_timing"]["outputs"][i]
                    head["name"] = row["output_name"] = secondary_name
                    if preferred:
                        head["refresh_mhz"] = 60004 if prime else 74998
                        row["refresh_interval_ms"] = 1e6 / head["refresh_mhz"]
                        row["flips"].update(modesets=0)
                    elif label == "pre_vt":
                        row["flips"].update(queued=3, completed=3, modesets=1)
                secondary = (KMS.PRIMARY if prime else (1280, 720)) if preferred else KMS.SECONDARY
                w, h = secondary if i else KMS.PRIMARY
                if prime and i:
                    self.data["prime_" + label] = prime_state(w, h)
                identity = dict(connector=head["name"], stable_key=head["name"] + ":RHT:1234")
                head.update(id=i, identity=identity, geometry=dict(x=x, y=y, width=w, height=h), scale=scale,
                            hdr_capable=False, hdr_metadata=None,
                            color_management=dict(selected_transfer_function="srgb"),
                            vrr=dict(supported=False, current_enabled=False,
                                     control=dict(mode="auto", state="unsupported", target_enabled=None)))
                head["refresh_rate_hz"] = head["refresh_mhz"] / 1000
                monitors.append(dict(name=head["name"], output_id=i, connector=identity["stable_key"],
                                     x=x, y=y, w=w, h=h, scale=scale, refresh_mhz=head["refresh_mhz"]))
                vrr.append(dict(output=head["name"], enabled=False))
                last = dict(presented_at_monotonic_ms=1000 + i, hdr_metadata_active=False,
                            colorspace_signal="default_sdr", target_transfer_function="srgb")
                delivery.append(dict(output_name=head["name"], participating=True, last_success=last))
            if multi_gpu:
                refusals = []
                for i, row in enumerate(state["presentation_timing"]["outputs"]):
                    row.update(render_device="/dev/dri/card0", scanout_device=f"/dev/dri/card{i}",
                               scanout_buffer_path="cpu_copy" if i else "local", scanout_sync="cpu_copy" if i else None)
                    if prime and i:
                        row.update(scanout_buffer_path="prime", scanout_fourcc="XR24", scanout_sync="render_complete")
                        if label in ("lower", "upper"):
                            count = 3 if label == "lower" else 4
                            row["flips"].update(queued=count, completed=count)
                    reason = "scanout_chain_cross_device" if i else "scanout_chain_framebuffer_bit_depth"
                    refusals.append(dict(output=row["output_name"], refusal=reason))
                state["color_management"] = dict(session_policy=dict(hdr_enable_refusals=refusals))
            state["metrics"] = dict(vrr_active=False, input_latency_measurement="wayland_pointer_to_render_end",
                                    input_latency_samples=int(label == "final_vt"),
                                    input_latency_p50_ms=3, input_latency_p95_ms=3, input_latency_p99_ms=3)
            state["render_decisions"] = dict(vrr=dict(active=False, outputs=vrr[::-1]))
            state["hdr"] = dict(capable_output_count=0)
            state["color_delivery"] = dict(outputs=delivery[::-1])
            if label in ("blanked", "dark_motion"):
                state["outputs"].pop()
                monitors.pop()
                delivery[1].update(participating=False, last_success=None)
                for key in ("scanout_buffer_path", "scanout_fourcc", "scanout_modifier", "scanout_sync"):
                    state["presentation_timing"]["outputs"][1].pop(key, None)
            if label == "awakened":
                state["presentation_timing"]["outputs"][1]["flips"].update(queued=3, completed=3)
            self.data[label] = dict(wayland_status=state)
            self.data["monitors_" + label] = dict(success=True, data=monitors[::-1])
        for label, ident in (("arranged", 1), ("final_vt", 1), ("blanked", 2), ("dark_motion", 2), ("awakened", 3)):
            disabled = label in ("blanked", "dark_motion")
            heads = [dict(name="Virtual-1", enabled=True), dict(name=secondary_name, enabled=not disabled)]
            tx = dict(id=ident, success=True, failed_outputs=[], rollback_attempted=False, outputs_after=heads)
            self.data[label]["wayland_status"]["output_management"] = dict(
                last_transaction=tx, soft_disabled_outputs=[secondary_name] if disabled else [])
        for label in ("before_vt_inputs", "after_vt_inputs"):
            runtime = dict(active=True, devices=[dict(identifier="keyboard")])
            self.data[label] = dict(success=True, data=dict(runtime=runtime))
        paused = dict(provider="libinput", state="suspended", session_active=False, operational=False)
        self.data["paused_gesture"] = dict(success=True, data=dict(runtime=paused))

    def test_vertical_layout_and_scale_survive_hotplug_and_vt(self):
        result = KMS.validate_recovery(self.data.__getitem__)
        self.assertTrue(result["passed"])
        self.assertEqual(result["initial_refresh_mhz"]["Virtual-2"], 74998)
        self.assertEqual(result["refresh_mhz"], {"Virtual-1": 74993, "Virtual-2": 59870})
        self.data["pre_vt"]["wayland_status"]["outputs"][1]["scale"] = 1.0
        with self.assertRaisesRegex(RuntimeError, "pre_vt lost layout"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_mixed_refresh_requires_a_new_frame_on_the_retained_crtc(self):
        row = self.data["pre_vt"]["wayland_status"]["presentation_timing"]["outputs"][1]
        for change in (dict(modesets=0), dict(queued=2, completed=2)):
            original = row["flips"].copy()
            row["flips"].update(change)
            with self.subTest(change=change), self.assertRaisesRegex(RuntimeError, "new mode"):
                KMS.validate_recovery(self.data.__getitem__)
            row["flips"] = original
        row["output_generation"] = 10
        with self.assertRaisesRegex(RuntimeError, "new mode"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_mixed_refresh_must_stay_enabled_and_keep_per_output_clocks(self):
        timing = self.data["post_vt"]["wayland_status"]["presentation_timing"]
        timing["mixed_refresh_enabled"] = False
        with self.assertRaisesRegex(RuntimeError, "mixed refresh disabled"):
            KMS.validate_recovery(self.data.__getitem__)
        timing["mixed_refresh_enabled"] = True
        timing["outputs"][1]["refresh_interval_ms"] = timing["outputs"][0]["refresh_interval_ms"]
        with self.assertRaisesRegex(RuntimeError, "mode timing"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_refused_vrr_needs_a_specific_error_and_unchanged_policy(self):
        self.data["arranged"]["wayland_status"]["outputs"][0]["vrr"]["control"]["mode"] = "on"
        with self.assertRaisesRegex(RuntimeError, "retained a VRR override"):
            KMS.validate_recovery(self.data.__getitem__)
        self.data["rejected_vrr"]["error"] = "unknown command: set_vrr"
        with self.assertRaisesRegex(RuntimeError, "missing VRR refusal"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_multi_gpu_matches_device_names_and_proves_independent_flips(self):
        self.make_snapshots(multi_gpu=True)
        result = KMS.validate_recovery(self.data.__getitem__, True)
        self.assertEqual(result["power"]["completed"], [[3, 2], [4, 2], [5, 2], [5, 3]])
        self.assertEqual(result["refresh_mhz"]["card1-Virtual-2"], 59870)
        rows = self.data["dark_motion"]["wayland_status"]["presentation_timing"]["outputs"]
        rows[0]["flips"].update(queued=4, completed=4)
        with self.assertRaisesRegex(RuntimeError, "advance independently"):
            KMS.validate_recovery(self.data.__getitem__, True)
        rows[0]["flips"].update(queued=5, completed=5)
        rows[1]["flips"].update(queued=3, completed=3)
        with self.assertRaisesRegex(RuntimeError, "secondary presented"):
            KMS.validate_recovery(self.data.__getitem__, True)
        self.data["connectors"][1] = "card0-Virtual-2"
        with self.assertRaisesRegex(RuntimeError, "one connector per card"):
            KMS.validate_recovery(self.data.__getitem__, True)

    def test_multi_gpu_rejects_misrouted_scanout_and_incorrect_hdr_refusals(self):
        self.make_snapshots(multi_gpu=True)
        state = self.data["post_vt"]["wayland_status"]
        rows = state["presentation_timing"]["outputs"]
        rows[1].update(scanout_buffer_path="prime", scanout_sync="in_fence_fd")
        result = KMS.validate_recovery(self.data.__getitem__, True)
        self.assertEqual(result["scanout_paths"]["post_vt"]["card1-Virtual-2"], "prime")
        for idx, key, bad in [(0, "scanout_buffer_path", "cpu_copy"), (1, "scanout_buffer_path", "local"),
                              (1, "render_device", "/dev/dri/card1"), (1, "scanout_device", "/dev/dri/card0")]:
            old, rows[idx][key] = rows[idx][key], bad
            with self.subTest(key=key, idx=idx), self.assertRaisesRegex(RuntimeError, "scanout route"):
                KMS.validate_recovery(self.data.__getitem__, True)
            rows[idx][key] = old
        state["color_management"]["session_policy"]["hdr_enable_refusals"][1]["refusal"] = None
        with self.assertRaisesRegex(RuntimeError, "cross-device HDR refusal"):
            KMS.validate_recovery(self.data.__getitem__, True)

    def test_card_cycle_retains_primary_and_restores_the_same_monitor(self):
        self.make_snapshots(multi_gpu=True)
        result = KMS.validate_recovery(self.data.__getitem__, True)
        self.assertEqual(result["primary_completed_during_card_cycle"],
                         dict(awakened=5, detached=6, detached_motion=7, reattached=8))
        timing = self.data["detached"]["wayland_status"]["presentation_timing"]
        primary = timing["outputs"][0]
        primary["output_generation"] = 24
        with self.assertRaisesRegex(RuntimeError, "replaced primary"):
            KMS.validate_recovery(self.data.__getitem__, True)
        primary["output_generation"] = 17
        active = self.data["reattached"]["wayland_status"]
        active["presentation_timing"]["outputs"][1]["output_generation"] = 23
        with self.assertRaisesRegex(RuntimeError, "reused secondary generation"):
            KMS.validate_recovery(self.data.__getitem__, True)
        active["outputs"][1]["scale"] = 1.0
        with self.assertRaisesRegex(RuntimeError, "reattached lost layout"):
            KMS.validate_recovery(self.data.__getitem__, True)

    def test_prime_compares_kernel_import_and_dma_buf_attachment(self):
        self.make_snapshots(prime=True)
        result = KMS.validate_recovery(self.data.__getitem__, prime=True)
        self.assertEqual(result["imported_framebuffers"]["reattached"], 41)
        self.assertEqual(result["cursor_crossings"]["upper"], [10, 4])
        lines = self.data["prime_post_vt"]
        for before, after in (("fb=41", "fb=0"), ("imported=yes", "imported=no"),
                              ("active=1", "active=0"), ("allocated by = jwm", "allocated by = [fbcon]"),
                              ("size[0]=1280x768", "size[0]=1024x768"), ("modifier=0x0", "modifier=0x20"),
                              ("0000:00:02.0", "0000:00:01.0"), ("virtio_gpu", "udmabuf"),
                              ("03932160", "03145728")):
            self.data["prime_post_vt"] = [s.replace(before, after) for s in lines]
            with self.subTest(before=before), self.assertRaisesRegex(RuntimeError, "post_vt"):
                KMS.validate_recovery(self.data.__getitem__, prime=True)

    def test_prime_rejects_wrong_ipc_path_format_vrr_target_or_stalled_card(self):
        self.make_snapshots(prime=True)
        row = self.data["lower"]["wayland_status"]["presentation_timing"]["outputs"][1]
        row["scanout_modifier"] = 0
        KMS.validate_recovery(self.data.__getitem__, prime=True)
        for key, bad in (("scanout_buffer_path", "cpu_copy"), ("scanout_modifier", 123),
                         ("scanout_fourcc", "AR24")):
            old, row[key] = row[key], bad
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "lower"):
                KMS.validate_recovery(self.data.__getitem__, prime=True)
            row[key] = old
        old = self.data["rejected_aux_vrr"]
        self.data["rejected_aux_vrr"] = self.data["rejected_vrr"]
        with self.assertRaisesRegex(RuntimeError, "VRR refusal"):
            KMS.validate_recovery(self.data.__getitem__, prime=True)
        self.data["rejected_aux_vrr"] = old
        row["flips"].update(queued=2, completed=2)
        with self.assertRaisesRegex(RuntimeError, "missing frame"):
            KMS.validate_recovery(self.data.__getitem__, prime=True)

    def test_composited_frames_require_matching_producer_sync(self):
        for prime in (True, False):
            self.make_snapshots(multi_gpu=True, prime=prime)
            rows = self.data["post_vt"]["wayland_status"]["presentation_timing"]["outputs"]
            for i, bad in [(0, "client_implicit"), (1, "client_acquire"),
                           (1, "client_in_fence_fd"), (1, None),
                           (1, "cpu_copy" if prime else "render_complete")]:
                old, rows[i]["scanout_sync"] = rows[i]["scanout_sync"], bad
                with self.subTest(prime=prime, i=i, bad=bad), self.assertRaisesRegex(
                        RuntimeError, "post_vt invalid scanout synchronization"):
                    KMS.validate_recovery(self.data.__getitem__, multi_gpu=True, prime=prime)
                rows[i]["scanout_sync"] = old

    def test_dark_secondary_must_withdraw_all_scanout_storage_evidence(self):
        for options in ({}, {"multi_gpu": True}, {"prime": True}):
            self.make_snapshots(**options)
            for label in (("blanked", "dark_motion") if options else ("blanked",)):
                row = self.data[label]["wayland_status"]["presentation_timing"]["outputs"][1]
                for key, stale in (("scanout_buffer_path", "prime"), ("scanout_fourcc", "XR24"),
                                   ("scanout_modifier", 0), ("scanout_sync", "in_fence_fd")):
                    row[key] = stale
                    with self.subTest(options=options, label=label, key=key), self.assertRaisesRegex(
                            RuntimeError, "dark secondary"):
                        KMS.validate_recovery(self.data.__getitem__, **options)
                    row[key] = None
                KMS.validate_recovery(self.data.__getitem__, **options)

    def test_monitor_and_scanout_must_agree_after_return(self):
        self.data["monitors_post_vt"]["data"][0]["y"] = 0
        with self.assertRaisesRegex(RuntimeError, "post_vt lost layout"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_same_geometry_cannot_hide_a_stale_monitor_id_scale_or_clock(self):
        mon = self.data["monitors_post_vt"]["data"][0]
        for key, wrong, error in (("output_id", 0, "stale identity"), ("connector", "Virtual-1", "stale identity"),
                                  ("scale", 1.0, "lost layout"), ("refresh_mhz", 74998, "changed refresh")):
            old, mon[key] = mon[key], wrong
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, error):
                KMS.validate_recovery(self.data.__getitem__)
            mon[key] = old

    def test_blanking_is_not_a_connector_removal(self):
        self.data["blanked"]["wayland_status"]["presentation_timing"]["outputs"].pop()
        with self.assertRaisesRegex(RuntimeError, "blanked policy and presentation"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_blanked_output_cannot_participate_or_stay_in_the_wm(self):
        row = self.data["blanked"]["wayland_status"]["color_delivery"]["outputs"][0]
        row["participating"] = True
        with self.assertRaisesRegex(RuntimeError, "inactive output"):
            KMS.validate_recovery(self.data.__getitem__)
        row["participating"] = False
        self.data["monitors_blanked"] = self.data["monitors_final_vt"]
        with self.assertRaisesRegex(RuntimeError, "blanked stale WM"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_secondary_must_stop_then_present_a_new_frame(self):
        for label, count in (("blanked", 3), ("awakened", 2)):
            flips = self.data[label]["wayland_status"]["presentation_timing"]["outputs"][1]["flips"]
            old = flips["completed"]
            flips.update(queued=count, completed=count)
            with self.subTest(label=label), self.assertRaisesRegex(RuntimeError, "secondary presented"):
                KMS.validate_recovery(self.data.__getitem__)
            flips.update(queued=old, completed=old)

    def test_power_change_requires_new_transaction_and_secondary_lifetime(self):
        wake = self.data["awakened"]["wayland_status"]
        wake["output_management"]["last_transaction"]["id"] = 2
        with self.assertRaisesRegex(RuntimeError, "reused power transaction"):
            KMS.validate_recovery(self.data.__getitem__)
        wake["output_management"]["last_transaction"]["id"] = 3
        wake["presentation_timing"]["outputs"][1]["output_generation"] = 18
        with self.assertRaisesRegex(RuntimeError, "stale secondary power generation"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_recovery_needs_fresh_pointer_evidence_after_resume(self):
        self.data["final_vt"]["wayland_status"]["metrics"]["input_latency_samples"] = 0
        with self.assertRaisesRegex(RuntimeError, "fresh compositor sample"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_recovery_rejects_a_recycled_generation_even_from_a_retired_head(self):
        for label in ("post_vt", "final_vt"):
            rows = self.data[label]["wayland_status"]["presentation_timing"]["outputs"]
            rows[1]["output_generation"] = 2
        with self.assertRaisesRegex(RuntimeError, "VT recycled"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_recovery_rejects_a_failed_monitor_query_with_stale_geometry(self):
        self.data["monitors_final_vt"]["success"] = False
        with self.assertRaisesRegex(RuntimeError, "monitor query failed"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_recovery_rejects_a_rolled_back_layout(self):
        tx = self.data["arranged"]["wayland_status"]["output_management"]["last_transaction"]
        tx["rollback_attempted"] = True
        with self.assertRaisesRegex(RuntimeError, "layout transaction failed"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_same_dimensions_and_consistent_timing_cannot_hide_a_mode_change(self):
        state = self.data["post_vt"]["wayland_status"]
        state["outputs"][1].update(refresh_mhz=60000, refresh_rate_hz=60)
        state["presentation_timing"]["outputs"][1]["refresh_interval_ms"] = 1e6 / 60000
        with self.assertRaisesRegex(RuntimeError, "changed refresh"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_vrr_metrics_and_render_decisions_must_agree_with_the_heads(self):
        state = self.data["final_vt"]["wayland_status"]
        vrr = state["render_decisions"]["vrr"]
        for row, key in ((state["metrics"], "vrr_active"), (vrr, "active"), (vrr["outputs"][0], "enabled")):
            row[key] = True
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "fixed-rate VRR"):
                KMS.validate_recovery(self.data.__getitem__)
            row[key] = False

    def test_sdr_needs_an_actual_confirmed_delivery_on_each_head(self):
        row = self.data["post_vt"]["wayland_status"]["color_delivery"]["outputs"][0]
        for key, value in (("presented_at_monotonic_ms", 999), ("presented_at_monotonic_ms", None),
                           ("hdr_metadata_active", True), ("colorspace_signal", "bt2020_rgb"),
                           ("target_transfer_function", "pq")):
            old = row["last_success"][key]
            row["last_success"][key] = value
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "unconfirmed SDR"):
                KMS.validate_recovery(self.data.__getitem__)
            row["last_success"][key] = old
        row["last_success"] = None
        with self.assertRaisesRegex(RuntimeError, "unconfirmed SDR"):
            KMS.validate_recovery(self.data.__getitem__)

    def test_fixed_rate_sdr_cannot_claim_vrr_or_hdr(self):
        head = self.data["final_vt"]["wayland_status"]["outputs"][0]
        for row, key in ((head, "hdr_capable"), (head["vrr"], "current_enabled")):
            row[key] = True
            with self.assertRaisesRegex(RuntimeError, "incorrectly advertised"):
                KMS.validate_recovery(self.data.__getitem__)
            row[key] = False


class TripleTests(unittest.TestCase):
    def setUp(self):
        names = ["Virtual-1", "card1-Virtual-2", "card2-VGA-1"]
        self.data = dict(connectors=["card0-Virtual-1", *names[1:]])
        for frame, label in enumerate(KMS.TRIPLE_CURSOR, 1):
            reattached = label in ("reattached", "restored")
            state = snapshot(100, frame, 1, 27 if reattached else 2, 3)
            timing = state["presentation_timing"]
            timing["mixed_refresh_enabled"] = True
            monitors, refusals, delivery, vrr = [], [], [], []
            for i, name in enumerate(names):
                head, row = state["outputs"][i], timing["outputs"][i]
                row.update(output_name=name, render_device="/dev/dri/card0", scanout_device=f"/dev/dri/card{i}",
                           scanout_buffer_path=("local", "cpu_copy", "prime")[i], scanout_fourcc="XR24",
                           scanout_sync=(None, "cpu_copy", "render_complete")[i])
                row["flips"].update(queued=frame, completed=frame,
                                    modesets=int(i == 1 and label != "initial" and not reattached))
                if i == 1 and label.startswith("pair"):
                    continue
                if i == 1 and label == "initial":
                    head["refresh_mhz"] = 74998
                    row["refresh_interval_ms"] = 1e6 / head["refresh_mhz"]
                x, rate = [0, 1024, 2304][i], head["refresh_mhz"]
                w, h = (1280, 720 if label == "initial" else 768) if i == 1 else (1024, 768)
                identity = dict(connector=name, stable_key=f"display-{i}")
                head.update(id=i, name=name, identity=identity, refresh_rate_hz=rate / 1000,
                            geometry=dict(x=x, y=0, width=w, height=h), scale=1,
                            hdr_capable=False, hdr_metadata=None, color_management=dict(selected_transfer_function="srgb"),
                            vrr=dict(supported=False, current_enabled=False,
                                     control=dict(mode="auto", state="unsupported", target_enabled=None)))
                monitors.append(dict(name=name, output_id=i, connector=identity["stable_key"],
                                     x=x, y=0, w=w, h=h, scale=1, refresh_mhz=rate))
                reason = "scanout_chain_cross_device" if i else "scanout_chain_framebuffer_bit_depth"
                refusals.append(dict(output=name, refusal=reason))
                vrr.append(dict(output=name, enabled=False))
                last = dict(presented_at_monotonic_ms=1000 + i, hdr_metadata_active=False,
                            colorspace_signal="default_sdr", target_transfer_function="srgb")
                delivery.append(dict(output_name=name, participating=True, last_success=last))
                if i != 2:
                    self.data[f"prime_{i}_{label}"] = ["active=1", "allocated by = jwm", "format=XR24 little-endian",
                                                       "modifier=0x0", f"size[0]={w}x{h}", "imported=no"]
            if label.startswith("pair"):
                state["outputs"].pop(1)
                timing["outputs"].pop(1)
            state["metrics"] = dict(vrr_active=False)
            state["render_decisions"] = dict(vrr=dict(active=False, outputs=vrr))
            state["hdr"] = dict(capable_output_count=0)
            state["color_delivery"] = dict(outputs=delivery)
            state["color_management"] = dict(session_policy=dict(hdr_enable_refusals=refusals))
            self.data[label] = dict(wayland_status=state)
            self.data["prime_" + label] = prime_state(1024, 768, "0000:00:03.0")
            self.data["monitors_" + label] = dict(success=True, data=monitors[::-1])

    def rows(self, label):
        return self.data[label]["wayland_status"]["presentation_timing"]["outputs"]

    def test_route_survives_middle_card_removal_and_rebind(self):
        self.rows("restored").reverse()
        result = KMS.validate_triple(self.data.__getitem__)
        self.assertEqual(result["generations"]["pair_left"], {"Virtual-1": 1, "card2-VGA-1": 3})
        self.assertEqual(result["generations"]["restored"]["card1-Virtual-2"], 27)
        self.rows("pair_left")[1]["scanout_device"] = "/dev/dri/card1"
        with self.assertRaisesRegex(RuntimeError, "invalid scanout route"):
            KMS.validate_triple(self.data.__getitem__)

    def test_cannot_claim_prime_without_matching_import(self):
        self.data["prime_pair"][-1] = "0000:00:02.0"
        with self.assertRaisesRegex(RuntimeError, "no matching virtio DMA-BUF"):
            KMS.validate_triple(self.data.__getitem__)

    def test_cpu_copy_needs_local_storage(self):
        self.data["prime_1_initial"][-1] = "imported=yes"
        with self.assertRaisesRegex(RuntimeError, "local XR24"):
            KMS.validate_triple(self.data.__getitem__)

    def test_watchdog_repoll_follows_the_crtc_across_reordering(self):
        for label in ("pair_right", "pair_left", "reattached", "restored"):
            self.rows(label)[-1]["flips"]["watchdog_repolls"] = 1
        self.rows("left")[1]["flips"]["watchdog_repolls"] = 1
        result = KMS.validate_triple(self.data.__getitem__)
        self.assertEqual(result["watchdog_repolls"]["restored"]["card2-VGA-1"], 1)
        self.assertEqual(result["watchdog_repolls"]["restored"]["card1-Virtual-2"], 0)
        for label, count in (("pair_right", 2), ("pair_left", 0)):
            row = self.rows(label)[-1]
            row["flips"]["watchdog_repolls"] = count
            with self.assertRaisesRegex(RuntimeError, "inconsistent watchdog dispatches"):
                KMS.validate_triple(self.data.__getitem__)
            row["flips"]["watchdog_repolls"] = 1

    def test_recovery_counts_cannot_explain_missing_measurements(self):
        for field, value in (("blocking_repaints", 1), ("watchdog_repolls", -1), ("watchdog_repolls", 2)):
            flips = self.rows("initial")[0]["flips"]
            flips[field] = value
            with self.assertRaisesRegex(RuntimeError, "unexpected recovery counts"):
                KMS.validate_triple(self.data.__getitem__)
            del flips[field]

    def test_reattached_sdr_delivery_requires_its_own_timestamp(self):
        state = self.data["restored"]["wayland_status"]
        last = state["color_delivery"]["outputs"][1]["last_success"]
        # The neighboring PRIME display has a valid but unrelated event.
        last["presented_at_monotonic_ms"] = self.rows("restored")[2]["last_vblank_monotonic_ms"]
        with self.assertRaisesRegex(RuntimeError, "unconfirmed SDR delivery on card1"):
            KMS.validate_triple(self.data.__getitem__)

    def test_only_middle_card_modesets(self):
        self.rows("arranged")[2]["flips"]["modesets"] = 1
        with self.assertRaisesRegex(RuntimeError, "unexpected modeset"):
            KMS.validate_triple(self.data.__getitem__)

    def test_neither_survivor_can_stall_or_restart(self):
        for index in (0, 1):
            row = self.rows("pair_right")[index]
            row["flips"].update(queued=6, completed=6)
            with self.assertRaisesRegex(RuntimeError, "missing flip"):
                KMS.validate_triple(self.data.__getitem__)
            row["flips"].update(queued=7, completed=7)
            generation = row["output_generation"]
            row["output_generation"] = 28
            with self.assertRaisesRegex(RuntimeError, "replaced"):
                KMS.validate_triple(self.data.__getitem__)
            row["output_generation"] = generation

    def test_middle_generation_must_be_new(self):
        for label in ("reattached", "restored"):
            self.rows(label)[1]["output_generation"] = 2
        with self.assertRaisesRegex(RuntimeError, "reused output generation"):
            KMS.validate_triple(self.data.__getitem__)

    def test_surviving_third_console_must_erase_cursor(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for label, (target, x, y) in KMS.TRIPLE_CURSOR.items():
                for i in KMS.triple_cards(label):
                    frame = KMS.Image.new("RGB", KMS.triple_size(label, i), KMS.BACKGROUND)
                    if i == target:
                        frame.paste("white", (x, y, x + 12, y + 21))
                    frame.save(out / (label + KMS.HEAD_SUFFIX[i] + ".png"))
            KMS.validate_triple_pixels(out)
            (out / "pair_left-third.png").write_bytes((out / "pair_right-third.png").read_bytes())
            with self.assertRaisesRegex(RuntimeError, "stale cursor"):
                KMS.validate_triple_pixels(out)


class PresentationTests(unittest.TestCase):
    def setUp(self):
        self.events = [["start"]]
        for i in range(1, 13):
            self.events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 12 else i % 3)])
            self.events.append(["dma_presented", str(i), "0" if i <= 3 else "8"])
            if i == 6:
                self.events.append(["paused", "6"])
        self.events[2] = ["dma_discarded", "1"]

    def test_feedback_distinguishes_direct_and_composited_frames(self):
        self.assertEqual(KMS.dma_feedback(self.events, 12, True, 6),
                         dict(committed=12, zero_copy=9, composed=2, discarded=1, last_slot=3))
        for row in self.events:
            if row[0] == "dma_presented":
                row[2] = "0"
        self.assertEqual(KMS.dma_feedback(self.events, 12, False, 6)["composed"], 11)
        with self.assertRaisesRegex(RuntimeError, "wrong settled"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_composed_measurement_starts_after_the_client_pauses(self):
        events = []
        for i in range(1, 49):
            events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 48 else i % 3)])
            if i == 24:
                events.append(["paused", "24"])
            events.append(["dma_discarded", str(i)] if i < 24 else ["dma_presented", str(i), "0"])
        read = {"composed_events": events}.__getitem__
        proof, _ = KMS.dma_stream(read, "composed", 24)
        self.assertEqual(proof["composed"], 25)
        events[events.index(["dma_presented", "25", "0"])] = ["dma_discarded", "25"]
        with self.assertRaisesRegex(RuntimeError, "wrong settled presentation route at commit 25"):
            KMS.dma_stream(read, "composed", 24)

    def test_missing_repeated_or_misplaced_barrier_fails(self):
        marker = ["paused", "6"]
        split = self.events.index(marker)
        before, after = self.events[:split], self.events[split + 1:]
        for events in (before + after, self.events + [marker], [marker] + before + after,
                       before + [["paused", "7"]] + after, before + after + [marker]):
            with self.assertRaisesRegex(RuntimeError, "barrier"):
                KMS.dma_feedback(events, 12, True, 6)

    def test_missing_repeated_or_premature_feedback_fails(self):
        for events in (self.events[:-1], self.events + self.events[-1:],
                       [self.events[2], *self.events]):
            with self.assertRaisesRegex(RuntimeError, "feedback"):
                KMS.dma_feedback(events, 12, True, 6)

    def test_wrong_flags_or_late_discard_fail(self):
        for last in (["dma_presented", "12", "9"], ["dma_discarded", "12"]):
            with self.assertRaises(RuntimeError):
                KMS.dma_feedback(self.events[:-1] + [last], 12, True, 6)

    def test_composed_run_must_never_claim_zero_copy(self):
        for row in self.events:
            if row[0] == "dma_presented" and row[1] != "4":
                row[2] = "0"
        with self.assertRaisesRegex(RuntimeError, "false zero-copy"):
            KMS.dma_feedback(self.events, 12, False, 6)

    def test_no_buffer_rotation_fails(self):
        for row in self.events:
            if row[0] == "dma_commit" and row[1] != "12":
                row[4] = "0"
        with self.assertRaisesRegex(RuntimeError, "rotation"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_final_buffer_is_distinct_from_every_previous_buffer(self):
        self.events[-2][-1] = "1"
        with self.assertRaisesRegex(RuntimeError, "sequence"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_no_desktop_redraws_or_other_head_work_in_the_stable_interval(self):
        def row(n):
            return dict(output_generation=10, direct_repaints=n,
                        flips=dict(queued=n, completed=n, direct_completed=n))
        before, after = [row(3), row(2)], [row(123), row(2)]
        result = KMS.steady_repaints(before, after, 120)
        self.assertEqual(result[0]["direct_repaints"], 120)
        after[1]["flips"]["queued"] += 1
        with self.assertRaisesRegex(RuntimeError, "idle head"):
            KMS.steady_repaints(before, after, 120)
        after[0]["direct_repaints"] -= 1
        with self.assertRaisesRegex(RuntimeError, "missing steady"):
            KMS.steady_repaints(before, after, 120)


class RetainedBufferTests(unittest.TestCase):
    def setUp(self):
        events = []
        for i in range(1, 85):
            events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 84 else i % 3)])
            events.append(["dma_presented", str(i), "8"])
            if i == 24:
                events.append(["paused", "24"])
        self.data = {"recovery_events": events}
        for label, generations in (
            ("ready", (1, 2)), ("vt", (3, 4)), ("unplugged", (3,)), ("plugged", (3, 5)),
            ("reset", (3, 5)), ("restored", (3, 5)), ("final", (3, 5)), ("released", (3, 5)),
        ):
            key = "recovery" if label == "final" else "recovery_" + label
            frames = 24 if label == "ready" else 61 if label in ("final", "released") else 1
            state = snapshot(1 if label == "ready" else 2, frames, *generations)
            for idx, row in enumerate(state["presentation_timing"]["outputs"]):
                row["direct_repaints"] = 0 if idx else frames - 1
                row["flips"]["direct_completed"] = 0 if idx else frames
            state["direct_scanout"] = dict(active=label != "released")
            self.data[key] = {"wayland_status": state}

    def test_primary_continues_after_device_and_connector_changes(self):
        proof = KMS.validate_dma_recovery(self.data.__getitem__)
        self.assertEqual(proof["steady"][0]["direct_repaints"], 60)
        self.assertEqual(proof["steady"][1]["completed"], 0)

    def test_reopening_primary_when_only_secondary_changes_fails(self):
        head = self.data["recovery_unplugged"]["wayland_status"]["presentation_timing"]["outputs"][0]
        head["output_generation"] += 1
        with self.assertRaisesRegex(RuntimeError, "primary generation"):
            KMS.validate_dma_recovery(self.data.__getitem__)

    def test_still_active_after_exit_fails(self):
        self.data["recovery_released"]["wayland_status"]["direct_scanout"]["active"] = True
        with self.assertRaisesRegex(RuntimeError, "recovery_released"):
            KMS.validate_dma_recovery(self.data.__getitem__)


class VTTests(unittest.TestCase):
    def setUp(self):
        self.data = dict(pre_vt=snapshot(100, 30, 1, 2), post_vt=snapshot(200, 1, 3, 4),
                         final_vt=snapshot(200, 12, 3, 4))

    def test_fresh_session_and_frames(self):
        result = KMS.validate_vt(self.data, True)
        self.assertEqual(result["primary_completed_after_resume"], [1, 12])

    def test_input_must_discover_devices_before_another_physical_event(self):
        def reply(**runtime):
            return {"success": True, "data": {"runtime": runtime}}
        devices = [{"identifier": "keyboard"}, {"identifier": "pointer"}]
        cases = dict(before_vt_inputs=reply(active=True, devices=devices),
                     after_vt_inputs=reply(active=True, devices=devices[::-1]),
                     paused_gesture=reply(provider="libinput", state="suspended",
                                          session_active=False, operational=False))
        self.assertEqual(KMS.validate_vt_inputs(cases.__getitem__), 2)
        cases["after_vt_inputs"]["data"]["runtime"]["devices"] = []
        with self.assertRaisesRegex(RuntimeError, "input devices missing"):
            KMS.validate_vt_inputs(cases.__getitem__)
        cases["paused_gesture"]["data"]["runtime"]["session_active"] = True
        with self.assertRaisesRegex(RuntimeError, "suspended input"):
            KMS.validate_vt_inputs(cases.__getitem__)

    def test_switch_without_new_session_or_generation_fails(self):
        for bad in (snapshot(100, 31, 3, 4), snapshot(200, 1, 3, 2), snapshot(200, 1, 1, 4)):
            self.data["post_vt"] = bad
            with self.assertRaises(RuntimeError):
                KMS.validate_vt(self.data, True)

    def test_still_picture_after_failed_handoff_is_insufficient(self):
        for index in (0, 1):
            for fault in ("queue_failures", "cancelled", "stale_events", "unmeasured"):
                self.data["post_vt"] = snapshot(200, 1, 3, 4)
                self.data["post_vt"]["presentation_timing"]["outputs"][index]["flips"][fault] = 1
                with self.assertRaisesRegex(RuntimeError, "incomplete frame delivery"):
                    KMS.validate_vt(self.data, True)

    def test_single_head_requires_new_completed_frames(self):
        data = dict(pre_vt=snapshot(100, 30, 1), post_vt=snapshot(200, 2, 2),
                    final_vt=snapshot(200, 2, 2))
        with self.assertRaisesRegex(RuntimeError, "no new frame"):
            KMS.validate_vt(data, False)


if __name__ == "__main__":
    unittest.main()
