import os
from pathlib import Path
import socket
import tempfile
import unittest
from picture_capture_receipt import (
    inspect_picture_launch, source_version, verify_picture_row, quadrant_witness,
    video_caret_left_count, picker_snapshot, capture_owned_picker_failure, sample_picture, picture_window_snapshot, picture_accessible_snapshot, exact_picture_reader_window, exact_original_picture, contained_raster_bounds, exact_new_window, exact_mixed_video_window, replacement_refusal_failure_receipt,
)


class PictureReceipt(unittest.TestCase):
    def test_private_launch_identity_and_socket(self):
        caller, reply = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with tempfile.TemporaryDirectory() as temp, caller, reply:
            root = Path(temp)
            binary = root / "jwm-image-viewer"
            binary.touch()
            source = root / "picture.jpg"
            source.write_bytes(b"fixture")
            fixture = dict(path=source, source_version=source_version(source))
            proc = root / "42"
            (proc / "fd").mkdir(parents=True)
            (proc / "exe").symlink_to(binary)
            (proc / "status").write_text("PPid:\t21\n")
            (proc / "fd" / "4").symlink_to(f"/proc/self/fd/{reply.fileno()}")
            args = [b"jwm-image-viewer",b"--knowledge-capture",b"4",fixture["source_version"].encode(),b"--",os.fsencode(source)]
            (proc / "cmdline").write_bytes(b"\0".join(args)+b"\0")
            self.assertEqual(inspect_picture_launch(42,21,binary,fixture,root)["parent_pid"],21)
            with self.assertRaises(ValueError):
                inspect_picture_launch(42,22,binary,fixture,root)
            source.rename(root / "old")
            source.write_bytes(b"fixture")
            with self.assertRaises(ValueError):
                inspect_picture_launch(42,21,binary,fixture,root)

    def test_exact_row_and_independent_existing_records(self):
        fixture = dict(path="/tmp/test.jpg",document="doc",source_version="ab"*56,
                       frame={"width":32,"height":64},region={"left":9,"top":17,"right":26,"bottom":49})
        anchor = {"version":1,"frame":fixture["frame"],"selection":{"region":fixture["region"]}}
        uri = "jwm-knowledge:excerpt/"+"a"*32
        previous = {"old": ("old", b"/tmp/old", b"other", {})}
        value = ("doc", b"/tmp/test.jpg", bytes.fromhex("ab"*56+"cd"*32), anchor)
        rows = previous | {"a"*32:value}
        self.assertEqual(verify_picture_row(rows,previous,uri,fixture),anchor)
        for invalid in ({"a"*32:value}, rows | {"unexpected":value},
                        rows | {"a"*32:("wrong",*value[1:])}):
            with self.assertRaises(ValueError):
                verify_picture_row(invalid,previous,uri,fixture)

    def test_mixed_frame_stage_is_explicit_and_single_use(self):
        from video_seek_frame_receipt import FrameWitnessEvidence
        with self.assertRaises(ValueError):
            FrameWitnessEvidence().begin("mixed_video_after_restart", 1_400_000_000)
        receipt = FrameWitnessEvidence(mixed_picture=True)
        receipt.begin("mixed_video_after_restart", 1_400_000_000)
        self.assertEqual(receipt.stages["mixed_video_after_restart"]["expected_frame"],35)
        with self.assertRaises(ValueError):
            receipt.begin("mixed_video_after_restart", 1_400_000_000)

    def test_caret_moves_by_exact_suffix(self):
        video = "jwm-knowledge:excerpt/"+"a"*32
        picture = "jwm-knowledge:excerpt/"+"b"*32
        link = f"[来源]({video})"
        suffix = f"\n[来源]({picture})"
        self.assertEqual(video_caret_left_count(("note"+link+suffix).encode(),video),2+len(suffix))
        with self.assertRaises(ValueError):
            video_caret_left_count((link+link).encode(),video)

    def test_picker_snapshot_is_bounded_owner_checked_and_redacts_unknown_text(self):
        from types import SimpleNamespace
        from enum import Enum, auto
        Role = Enum("Role", "DIALOG FRAME WINDOW PUSH_BUTTON LIST_ITEM TEXT LABEL")
        State = Enum("State", "FOCUSED SHOWING SENSITIVE")
        atspi = SimpleNamespace(Role=Role, StateType=State)

        class Node:
            def __init__(self, role, label, pid=42):
                self.role, self.label, self.pid = role, label, pid
            def get_process_id(self): return self.pid
            def get_role(self): return self.role
            def get_name(self): return self.label
            def get_state_set(self):
                return SimpleNamespace(contains=lambda value: value in (State.SHOWING, State.FOCUSED))

        root = Node(Role.FRAME, "private note title")
        chooser = Node(Role.DIALOG, "选择已收录的 Picture 文件")
        report = picker_snapshot(root,42,lambda _: iter([root,chooser]),atspi)
        self.assertTrue(report["root_matches"])
        self.assertEqual(report["nodes"][0]["label"], "other")
        self.assertEqual(report["nodes"][1]["label"], "picture_picker")
        self.assertTrue(report["nodes"][1]["showing"])
        self.assertNotIn("private note title", str(report))
        wrong = picker_snapshot(root,21,lambda _: self.fail("must not traverse wrong root"),atspi)
        self.assertFalse(wrong["root_matches"])
        bounded = picker_snapshot(root,42,lambda _: iter([chooser]*500),atspi)
        self.assertTrue(bounded["truncated"])
        self.assertEqual(len(bounded["nodes"]),24)

    def test_failure_screenshot_checks_owner_on_both_sides_and_never_overwrites(self):
        try:
            from PIL import Image
        except ImportError:
            self.skipTest("Pillow is installed in native marked fixture job")
        from io import BytesIO
        stream = BytesIO()
        Image.new("RGB",(64,32),"red").save(stream,format="PNG")
        png = stream.getvalue()
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)/"failure.png"
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _: 7,path,
                                                           sample=lambda: self.fail("wrong owner must not capture"))["outcome"],"owner_before")
            pids = iter([42,7])
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _: next(pids),path,
                                                           sample=lambda:png)["outcome"],"owner_after")
            self.assertFalse(path.exists())
            result = capture_owned_picker_failure("123",42,lambda _:42,path,sample=lambda:png)
            self.assertEqual(result["outcome"],"saved")
            self.assertEqual((result["width"],result["height"]),(64,32))
            self.assertEqual(path.read_bytes(),png)
            self.assertEqual(capture_owned_picker_failure("123",42,lambda _:42,path,
                                                           sample=lambda:png)["outcome"],"unavailable")
            self.assertEqual(path.read_bytes(),png)

    def test_pixel_receipt_is_from_the_same_capture_and_preserves_gate(self):
        try:
            from PIL import Image, ImageOps
        except ImportError:
            self.skipTest("Pillow is required and checked again by the native mixed-picture runner")
        from io import BytesIO
        from types import SimpleNamespace
        from unittest.mock import patch
        fixture = Path(__file__).resolve().parents[2] / "crates/jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"
        with Image.open(fixture) as raw:
            oriented = ImageOps.exif_transpose(raw).convert("RGB")
        for image, bounds, expected_stage, matched in [
            (oriented, (0, 0, 32, 64), "matched", True),
            (ImageOps.mirror(oriented), (0, 0, 32, 64), "quadrant_geometry", False),
            (Image.new("RGB", (32, 64), "blue"), (0, 0, 32, 64), "quadrant_counts", False),
            (oriented, (-1, 0, 32, 64), "crop_bounds", False),
        ]:
            with self.subTest(stage=expected_stage):
                stream = BytesIO()
                image.save(stream, format="PNG")
                receipt = {}
                with patch("picture_capture_receipt.subprocess.run",
                           return_value=SimpleNamespace(stdout=stream.getvalue())) as capture:
                    result = sample_picture("123", bounds, sample=receipt)
                capture.assert_called_once()
                self.assertEqual(result is not None, matched)
                self.assertEqual(receipt["capture_size"], [32, 64])
                self.assertEqual(receipt["pixel_stage"], expected_stage)
                if expected_stage != "crop_bounds":
                    self.assertEqual(set(receipt["quadrant_samples"]), {"blue", "red", "yellow", "green"})

    def test_letterboxed_full_raster_must_be_visible_and_oriented(self):
        try:
            from PIL import Image, ImageOps
        except ImportError:
            self.skipTest("Pillow is required and checked again by the native mixed-picture runner")
        from io import BytesIO
        from types import SimpleNamespace
        from unittest.mock import patch
        fixture = Path(__file__).resolve().parents[2] / "crates/jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"
        with Image.open(fixture) as raw:
            oriented = ImageOps.exif_transpose(raw).convert("RGB")
        # Real failed artifact: allocation extends 52 pixels past the X11
        # client. The portrait raster itself fits entirely in the client.
        bounds = (517, 174, 1172, 477)
        frame = (32, 64)
        fit = contained_raster_bounds(bounds, frame)
        self.assertEqual(fit, (768, 174, 921, 477))
        raster = oriented.resize((fit[2]-fit[0], fit[3]-fit[1]))
        canvas = Image.new("RGB", (1120, 720), "black")
        canvas.paste(raster, fit[:2])
        mirrored = Image.new("RGB", canvas.size, "black")
        mirrored.paste(ImageOps.mirror(raster), fit[:2])
        unrelated = Image.new("RGB", canvas.size, "black")
        unrelated.paste(raster, (60, 174))
        for image, widget, expected in [(canvas, bounds, True),
                                        (mirrored, bounds, False),
                                        (unrelated, bounds, False),
                                        (canvas, (817,174,1472,477), False),
                                        (canvas, (517,-10,1172,293), False)]:
            stream = BytesIO()
            image.save(stream, format="PNG")
            receipt = {}
            with patch("picture_capture_receipt.subprocess.run",
                       return_value=SimpleNamespace(stdout=stream.getvalue())) as capture:
                actual = sample_picture("123", widget, frame=frame, sample=receipt)
            capture.assert_called_once()
            self.assertEqual(actual is not None, expected)
        self.assertIsNone(contained_raster_bounds((0, 0, 0, 1), frame))
        self.assertIsNone(contained_raster_bounds(bounds, (0, 64)))

    def test_reopen_receipt_is_bounded_and_does_not_retry_input_or_leak_labels(self):
        import ast
        from collections import deque
        from types import SimpleNamespace
        import time

        source = Path(__file__).with_name("native_notes_round_trip.py")
        function = next(n for n in ast.walk(ast.parse(source.read_text()))
                        if isinstance(n, ast.FunctionDef) and n.name == "follow_picture")
        factory = ast.parse("def factory():\n    picture_reopen_failure = None\n    return lambda: picture_reopen_failure")
        factory.body[0].body.insert(1, function)
        factory.body[0].body[-1] = ast.parse("return follow_picture, lambda: picture_reopen_failure").body[0]
        calls = []
        class Node:
            def __init__(self, name):
                self.name = name
            def get_name(self):
                return self.name
            def get_process_id(self): return 42
            def get_role(self): return 1
            def get_state_set(self):
                return SimpleNamespace(contains=lambda _: True)

        original, fresh = Node("original"), Node("fresh")
        app_children = [[original], [original, fresh]]
        def follow(_):
            calls.append("follow")
            app_children.pop(0)

        def wait(description, observe, transient):
            for _ in range(12):
                self.assertIsNone(observe())
            raise RuntimeError("original deadline")

        app = SimpleNamespace(get_child_count=lambda: len(app_children[0]),
                              get_child_at_index=lambda i: app_children[0][i])
        ns = dict(deque=deque, time=time, subprocess=__import__("subprocess"),
                  files=SimpleNamespace(pid=42), files_app=app, wid="original",
                  xsearch=lambda *args: {"1", "2"} if calls else {"1"}, xdotool=lambda *args: calls.append("focus"),
                  send_key=lambda *args: calls.append("keys"), follow_citation=follow,
                  exact_picture_reader_window=lambda prior, current, pid, owner: "2",
                  pid_for_window=lambda _: 42,
                  traverse=lambda _: iter([Node("private filename"), Node("已定位图片摘录原文。")]),
                  picture_path=Path("/private filename"),
                  Atspi=SimpleNamespace(StateType=SimpleNamespace(SHOWING=1), Role=SimpleNamespace(FRAME=1)),
                  transient=(), until=wait,
                  picture_window_snapshot=lambda *args: {"new_count": 0},
                  picture_accessible_snapshot=lambda *args: {"observed_new_accessibles": 1})
        exec(compile(ast.fix_missing_locations(factory), str(source), "exec"), ns)
        run, receipt = ns["factory"]()
        with self.assertRaisesRegex(RuntimeError, "original deadline"):
            run()
        self.assertEqual(calls, ["focus", "keys", "follow"])
        samples = receipt()["samples"]
        self.assertEqual(len(samples), 8)
        self.assertTrue(all(s["stage"] == "labels" for s in samples))
        self.assertTrue(all(s["labels"] == {"located": True, "source": False, "region": False} for s in samples))
        self.assertNotIn("private filename", str(samples))

    def test_failure_window_topology_only_records_owned_bounded_numeric_fields(self):
        from types import SimpleNamespace
        calls = []
        raw = """xwininfo: Window id: 0x2 "private title"
  Root window id: 0x1 (the root window)
  Parent window id: 0x1 (the root window)
  Absolute upper-left X: 5
  Absolute upper-left Y: 6
  Width: 1120
  Height: 720
  Map State: IsViewable
  Override Redirect State: no
"""
        def runner(argv, **kwargs):
            calls.append(argv)
            return SimpleNamespace(stdout=raw if argv[0] == "xwininfo" else
                "WM_TRANSIENT_FOR(WINDOW): window id # 0x3\n_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DIALOG, _NET_WM_WINDOW_TYPE_UNEXPECTED")
        receipt = picture_window_snapshot({"1"}, {"1", "2", "3", "bad"}, 42,
                                          lambda window: 42 if window == "2" else 7, runner=runner)
        self.assertEqual(receipt["new_count"], 3)
        self.assertEqual(len(calls), 2)
        good, bad = receipt["windows"]
        self.assertEqual((good["root"], good["parent"], good["transient_for"]), (1, 1, 3))
        self.assertEqual(good["types"], ["DIALOG", "other"])
        self.assertFalse(good["override_redirect"])
        self.assertEqual(good["geometry"]["width"], 1120)
        self.assertEqual(bad, {"window": 3, "owner_matches": False})
        self.assertNotIn("private title", str(receipt))

    def test_video_route_preserves_exact_one_and_diagnoses_disappearing_prior(self):
        prior = {"11","12","13"}
        for current, expected in [(prior | {"14"}, "14"),
                                  (prior | {"14","15"}, None),
                                  (prior - {"13"} | {"14"}, None),
                                  (prior, None)]:
            receipt = {}
            self.assertEqual(exact_new_window(prior, current, sample=receipt), expected)
            self.assertEqual(receipt["missing_prior"], len(prior-current))
            self.assertEqual(receipt["new_ids"], sorted(current-prior))
            self.assertEqual(receipt["missing_ids"], sorted(prior-current))
        sample = {}
        exact_new_window(prior, prior | {str(i) for i in range(100,200)} | {"unknown"}, sample=sample)
        self.assertEqual(sample["new_windows"], 101)
        self.assertEqual(len(sample["new_ids"]), 4)
        self.assertNotIn("unknown", str(sample))

    def test_exact_reader_distinguishes_witnessed_menu_from_second_real_client(self):
        import copy
        prior, current = {"11", "12", "13"}, {"11", "12", "13", "2097300", "2097312"}
        row = {"window": 2097300, "root": 543, "parent": 543, "override_redirect": False,
               "owner_matches": True, "owner_matches_after": True, "types": ["NORMAL"],
               "geometry": {"width": 1120, "height": 720, "map_state": "IsViewable"}}
        menu = {**row, "window": 2097312, "override_redirect": True, "types": ["MENU"],
                "geometry": {"width": 408, "height": 48, "map_state": "IsViewable"}}
        report = {"missing_prior": 0, "new_count": 2, "windows": [row, menu]}
        def select(receipt=report, windows=current):
            return exact_picture_reader_window(prior, windows, 42, lambda _: 42,
                                               snapshot=lambda *args: receipt)
        self.assertEqual(select(), "2097300")
        for change in [{"types": ["NORMAL"], "override_redirect": False},
                       {"types": ["DIALOG"]}, {"types": ["MENU", "NORMAL"]},
                       {"override_redirect": False}, {"owner_matches": False},
                       {"owner_matches_after": False}, {"parent": 99}, {"root": 99, "parent": 99},
                       {"geometry": {"width": 408, "height": 48, "map_state": "IsUnMapped"}},
                       {"error_type": "TimeoutExpired"}, {"window": 2097300}]:
            with self.subTest(change=change):
                invalid = copy.deepcopy(report)
                invalid["windows"][1].update(change)
                self.assertIsNone(select(invalid))
        self.assertIsNone(select({**report, "windows": [row]}))
        self.assertIsNone(select(windows=current - {"11"}))
        self.assertIsNone(select(windows=current | {"99"}))
        single = {**report, "new_count": 1, "windows": [row]}
        self.assertEqual(select(single, windows=prior | {"2097300"}), "2097300")
        self.assertIsNone(select({**single, "windows": [menu]}, windows=prior | {"2097312"}))
        self.assertIsNone(select({**single, "windows": [{**row, "owner_matches": False}]},
                                 windows=prior | {"2097300"}))

    def test_mixed_video_route_requires_proven_old_menu_and_fresh_normal(self):
        import copy
        prior = {"2097301", "2097317", "11", "12", "13"}
        current = prior - {"2097317"} | {"2097322"}
        def row(window, kind="NORMAL", redirect=False):
            return {"window": int(window), "root": 543, "parent": 543,
                    "override_redirect": redirect, "types": [kind],
                    "owner_matches": True, "owner_matches_after": True,
                    "geometry": {"width": 1120, "height": 720, "map_state": "IsViewable"}}
        before = {"new_count": 5, "windows": [row(v) for v in sorted(prior - {"2097317"})]
                  + [row("2097317", "MENU", True)]}
        after = {"new_count": 1, "windows": [row("2097322")]}
        def select(old=before, new=after, windows=current):
            return exact_mixed_video_window(prior, windows, old, new, "2097301")
        self.assertEqual(select(), "2097322")
        self.assertEqual(select(windows=prior | {"2097322"}), "2097322")
        for change in [{"types": ["NORMAL"], "override_redirect": False},
                       {"types": ["DIALOG"]}, {"types": ["MENU", "NORMAL"]},
                       {"override_redirect": False}, {"owner_matches": False},
                       {"owner_matches_after": False}, {"parent": 99},
                       {"root": 99, "parent": 99}, {"error_type": "TimeoutExpired"},
                       {"geometry": {"width": 50, "height": 40, "map_state": "IsUnMapped"}}]:
            with self.subTest(change=change):
                altered = copy.deepcopy(before)
                altered["windows"][-1].update(change)
                self.assertIsNone(select(old=altered))
        self.assertIsNone(select(old={**before, "windows": before["windows"][:-1]}))
        self.assertIsNone(select(old={}))
        for change in [{"types": ["MENU"], "override_redirect": True},
                       {"owner_matches": False}, {"owner_matches_after": False},
                       {"root": 99, "parent": 99}, {"error_type": "TimeoutExpired"}]:
            altered = copy.deepcopy(after)
            altered["windows"][0].update(change)
            self.assertIsNone(select(new=altered))
        self.assertIsNone(select(windows=current - {"2097301"}))
        self.assertIsNone(select(windows=current - {"11"}))
        self.assertIsNone(select(windows=current | {"99"}))
        self.assertIsNone(select(windows=prior))
        self.assertIsNone(select(windows=prior - {"11"} | {"2097322"}))

    def test_replacement_timeout_retains_both_bounded_topologies_without_admitting_windows(self):
        prior = {"2097220", "11", "12"}
        current = prior - {"2097220"} | {"2097225", "2097238"}
        prior_report = {"kind": "before"}
        samples = [{"result": "window_not_ready", "n": i} for i in range(12)]
        calls = []
        def snap(old, windows, pid, owner, **kw):
            calls.append((old, windows, pid, kw))
            return {"kind": "after", "ids": sorted(windows)}
        def collect(mixed=False):
            return replacement_refusal_failure_receipt("a"*40, prior, prior_report,
                samples, 42, lambda: current, lambda _: 42,
                mixed_picture=mixed, snapshot=snap)
        result = collect()
        self.assertEqual(result["prior_topology"], prior_report)
        self.assertEqual(result["x11"]["ids"], sorted(current))
        self.assertEqual(result["samples"], samples[-8:])
        self.assertEqual(calls[-1], (set(), current, 42, {"limit": 8}))
        self.assertIsNone(exact_new_window(prior, current))
        collect(True)
        self.assertEqual(calls[-1], (prior, current, 42, {}))

    def test_replacement_timeout_snapshot_error_is_evidence_not_success(self):
        def unavailable():
            raise TimeoutError("private arbitrary details should not enter receipt")
        result = replacement_refusal_failure_receipt("a"*40, {"1"}, {},
            [{"result": "window_not_ready"}], 42, unavailable, lambda _: 42)
        self.assertEqual(result["x11_error_type"], "TimeoutError")
        self.assertNotIn("x11", result)
        self.assertNotIn("private", str(result))
        self.assertEqual(result["kind"], "same-name-replacement-refusal")

    def test_mixed_replacement_route_only_allows_one_proven_menu_each_side(self):
        import copy
        prior = {"2097357", "2097303", "11", "12", "13", "14"}
        current = prior - {"2097357"} | {"2097362", "2097375"}
        def row(window, kind="NORMAL", redirect=False):
            return {"window": int(window), "root": 543, "parent": 543,
                    "types": [kind], "override_redirect": redirect,
                    "owner_matches": True, "owner_matches_after": True,
                    "geometry": {"width": 1120, "height": 720, "map_state": "IsViewable"}}
        before = {"new_count": 6, "windows": [row(v) for v in sorted(prior - {"2097357"})]
                  + [row("2097357", "MENU", True)]}
        after = {"new_count": 2, "windows": [row("2097362"), row("2097375", "MENU", True)]}
        def select(old=before, new=after, windows=current, allow=True):
            return exact_mixed_video_window(prior, windows, old, new, "2097303", allow_new_menu=allow)
        self.assertEqual(select(), "2097362")
        self.assertIsNone(select(allow=False))
        self.assertEqual(select(windows=current | {"2097357"}), "2097362")
        for change in [{"types": ["NORMAL"], "override_redirect": False},
                       {"types": ["TOOLTIP"]}, {"types": ["MENU", "NORMAL"]},
                       {"owner_matches": False}, {"owner_matches_after": False},
                       {"root": 99, "parent": 99}, {"error_type": "TimeoutExpired"}]:
            for report, where in [(before, "old"), (after, "new")]:
                with self.subTest(change=change, where=where):
                    invalid = copy.deepcopy(report)
                    invalid["windows"][-1].update(change)
                    self.assertIsNone(select(**{where: invalid}))
        self.assertIsNone(select(windows=current - {"2097303"}))
        self.assertIsNone(select(windows=current - {"11"}))
        self.assertIsNone(select(windows=current | {"99"}))
        self.assertIsNone(select(old={}))
        self.assertIsNone(select(new={**after, "windows": after["windows"][:1]}))
        self.assertIsNone(select(new={**after, "windows": list(reversed([row("2097362", "MENU", True),
                                                                       row("2097375", "MENU", True)]))}))

    def test_original_picture_requires_exact_alt_text_role_and_unique_owner(self):
        from types import SimpleNamespace
        atspi = SimpleNamespace(Role=SimpleNamespace(IMAGE=1), StateType=SimpleNamespace(SHOWING=2))

        class Node:
            def __init__(self, name="", description="", *, role=1, pid=42, showing=True):
                self.name, self.description, self.role = name, description, role
                self.pid, self.showing = pid, showing
            def get_name(self): return self.name
            def get_description(self): return self.description
            def get_role(self): return self.role
            def get_process_id(self): return self.pid
            def get_state_set(self): return SimpleNamespace(contains=lambda _: self.showing)

        # Both actual failure artifacts record eight showing IMAGE roles but
        # only one with description 原图 and zero with name 原图.
        description = Node(description="原图")
        unrelated = [Node(description=f"icon {i}") for i in range(7)]
        self.assertEqual(exact_original_picture(unrelated + [description], 42, atspi), (description, 1))
        named = Node(name="原图")
        self.assertEqual(exact_original_picture([named], 42, atspi), (named, 1))
        both = Node(name="原图", description="原图")
        self.assertEqual(exact_original_picture([both], 42, atspi), (both, 1))
        self.assertEqual(exact_original_picture([description, named], 42, atspi), (None, 2))
        self.assertEqual(exact_original_picture([description, Node(description="原图", pid=7)], 42, atspi), (None, 2))
        for node in [Node(name="原图", role=9), Node(description="原图备份"),
                     Node(name="原图", showing=False), Node(description="原图", pid=7)]:
            self.assertIsNone(exact_original_picture([node], 42, atspi)[0])
        self.assertEqual(exact_original_picture(unrelated, 42, atspi), (None, 0))

    def test_failure_accessible_receipt_distinguishes_new_frames_and_popups(self):
        from types import SimpleNamespace
        from enum import Enum, auto
        Role = Enum("Role", "FRAME DIALOG WINDOW IMAGE")
        State = Enum("State", "SHOWING")
        atspi = SimpleNamespace(Role=Role, StateType=State)

        class Node:
            def __init__(self, label, role=Role.FRAME, pid=42):
                self.label, self.role, self.pid = label, role, pid
            def get_process_id(self): return self.pid
            def get_role(self): return self.role
            def get_state_set(self): return SimpleNamespace(contains=lambda _: True)
            def get_name(self): return self.label
            def get_description(self): return "原图" if self.role == Role.IMAGE else ""

        old, new, popup = Node("old"), Node("private note"), Node("popup", Role.DIALOG, 8)
        nodes = [old, new, popup]
        app = SimpleNamespace(get_child_count=lambda: len(nodes), get_child_at_index=nodes.__getitem__)
        def walk(node):
            self.assertIs(node, new)
            return iter([Node("已定位图片摘录原文。"), Node("/private path"),
                         Node("图片区域（9, 17）至（26, 49），原图 32 × 64 像素"), Node("原图"), Node("private description", Role.IMAGE)])
        receipt = picture_accessible_snapshot(app, (old,), 42, walk, atspi, Path("/private path"))
        self.assertEqual(receipt["observed_new_accessibles"], 2)
        first, second = receipt["roots"]
        self.assertTrue(all(first["labels"].values()))
        self.assertEqual(first["image_count"], 1)
        self.assertEqual(first["image_role_count"], 1)
        self.assertEqual(first["image_description_matches"], 1)
        self.assertFalse(second["owner_matches"])
        self.assertNotIn("/private path", str(receipt))

    def test_oriented_quadrants_not_mirrored_or_flat(self):
        try:
            from PIL import Image, ImageOps
        except ImportError:
            self.skipTest("Pillow is installed by the native marked fixture job")
        fixture = Path(__file__).resolve().parents[2] / "crates/jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"
        with Image.open(fixture) as raw:
            image = ImageOps.exif_transpose(raw).convert("RGB")
        self.assertEqual(image.size,(32,64))
        self.assertIsNotNone(quadrant_witness(image))
        self.assertIsNone(quadrant_witness(ImageOps.mirror(image)))
        self.assertIsNone(quadrant_witness(Image.new("RGB",image.size,"blue")))


if __name__ == "__main__":
    unittest.main()
