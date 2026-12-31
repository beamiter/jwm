"""Private stock mpv X11 control; never alters the shipping player gate."""
import json
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time
import unittest
import os


KNOWN_CLASSES = {"jwm-player", "jwm-player-competitor", "mpv", "MPV"}
KNOWN_VO = {"gpu", "gpu-next", "x11", "xv", "sdl", "null", "drm", "wlshm", "vdpau", "vaapi"}


def category(value, known):
    if value is None:
        return None
    return value if isinstance(value, str) and value in known else "other"


def process_start(pid):
    try:
        stat = Path(f"/proc/{pid}/stat").read_text()
        return int(stat.rsplit(") ", 1)[1].split()[19])
    except (OSError, ValueError, IndexError):
        return None


def stock_executable(pid):
    try:
        return Path(os.readlink(f"/proc/{pid}/exe")).name == "mpv"
    except OSError:
        return False


def window_ids(tree):
    ids = []
    for line in tree.splitlines():
        match = re.match(r"^\s*(0x[0-9a-fA-F]+)(?:\s|$)", line)
        if match:
            value = int(match[1], 16)
            if value and value not in ids:
                ids.append(value)
    return ids[:24], max(0, len(ids) - 24)


def properties(output):
    pid = re.search(r"^_NET_WM_PID = (\d+)$", output, re.M)
    names = re.search(r'^WM_CLASS = "([^"\\]*)", "([^"\\]*)"$', output, re.M)
    return (int(pid[1]) if pid else None,
            [category(value, KNOWN_CLASSES) for value in names.groups()] if names else None)


def command(*args):
    try:
        result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                timeout=.5, check=True)
    except (subprocess.SubprocessError, OSError):
        return ""
    if len(result.stdout) > 65536:
        return ""
    return result.stdout.decode("utf-8", errors="replace")


def snapshot(processes):
    tree = command("xwininfo", "-root", "-tree")
    ids, omitted = window_ids(tree)
    found = {label: [] for label in processes}
    for xid in ids:
        pid, names = properties(command("xprop", "-notype", "-id", hex(xid),
                                        "_NET_WM_PID", "WM_CLASS"))
        for label, (process, start) in processes.items():
            if pid != process.pid or process.poll() is not None or start is None:
                continue
            stats = command("xwininfo", "-id", hex(xid), "-stats")
            if process_start(pid) != start or not stock_executable(pid):
                continue
            found[label].append({"xid": xid, "classes": names,
                                 "viewable": "Map State: IsViewable" in stats,
                                 "exact_pid_start": True})
    return {"tree_available": bool(tree), "omitted": omitted, "windows": found}


def reply(stream, request_id):
    # Read only a bounded number of bounded lines; ignore unrelated events.
    for _ in range(32):
        raw = stream.readline(65537)
        if not raw or len(raw) > 65536:
            return None
        try:
            message = json.loads(raw)
        except (ValueError, UnicodeError):
            return None
        if (not isinstance(message, dict) or type(message.get("request_id")) is not int
                or message["request_id"] != request_id):
            continue
        return message.get("data") if message.get("error") == "success" else None
    return None


def get_property(endpoint, prop):
    try:
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(.5)
            client.connect(str(endpoint))
            client.sendall(json.dumps({"command": ["get_property", prop],
                                       "request_id": 1}).encode() + b"\n")
            with client.makefile("rb") as stream:
                return reply(stream, 1)
    except OSError:
        return None


def make_clip(work):
    clip = work / "saved.mkv"
    a, b = work / "a.srt", work / "b.srt"
    a.write_text("1\n00:00:00,000 --> 00:00:03,000\nFirst\n")
    b.write_text("1\n00:00:00,000 --> 00:00:03,000\nSecond\n")
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi",
                    "-i", "testsrc2=size=320x200:rate=25", "-i", str(a), "-i", str(b),
                    "-map", "0:v", "-map", "1:s", "-map", "2:s", "-t", "4",
                    "-c:v", "mpeg4", "-c:s", "srt", str(clip)],
                   check=True, timeout=10)
    return clip


def run_stock(sdl_identity):
    with tempfile.TemporaryDirectory(prefix="jwm-stock-window-") as temp:
        work = Path(temp)
        clip = make_clip(work)
        processes, endpoints = {}, {}
        try:
            for label, name in (("competitor", "jwm-player-competitor"), ("target", "jwm-player")):
                endpoint = work / f"{label}.sock"
                # Same packaged mpv, clip, default video backend selection and
                # relevant graphical/file flags as the original Knowledge test.
                # This is a separate control, without JWM's Lua or fdclose IPC.
                env = os.environ.copy()
                # Baseline reproduces the old option-only behavior, independent
                # of an inherited desktop setting; treatment scopes the name
                # to just this stock decoder.
                env.pop("SDL_VIDEO_X11_WMCLASS", None)
                if sdl_identity:
                    env["SDL_VIDEO_X11_WMCLASS"] = name
                process = subprocess.Popen([
                    "mpv", "--no-config", "--no-terminal", "--input-terminal=no",
                    "--pause=yes", "--idle=no", "--force-window=yes", "--keep-open=no",
                    "--wayland-app-id=jwm-player", f"--x11-name={name}",
                    "--volume-max=100", "--ytdl=no", "--load-scripts=no",
                    "--access-references=no", "--load-unsafe-playlists=no",
                    "--osc=no", "--osd-bar=no", "--border=no", "--hwdec=auto-safe",
                    "--sub-auto=no", "--audio-file-auto=no", "--autoload-files=no",
                    "--input-default-bindings=yes", "--input-vo-keyboard=yes",
                    "--resume-playback=no", "--save-position-on-quit=no",
                    "--autofit=80%x80%", "--drag-and-drop=no",
                    f"--input-ipc-server={endpoint}", "--", str(clip)],
                    env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                processes[label] = (process, process_start(process.pid))
                endpoints[label] = endpoint
            deadline = time.monotonic() + 8
            receipt = {}
            while time.monotonic() < deadline:
                receipt = snapshot(processes)
                media = {}
                for label, endpoint in endpoints.items():
                    media[label] = {
                        "vo": category(get_property(endpoint, "current-vo"), KNOWN_VO),
                        "exact_source": get_property(endpoint, "path") == str(clip),
                        "duration_four_seconds": get_property(endpoint, "duration") == 4,
                        "paused": get_property(endpoint, "pause") is True}
                receipt["media"] = media
                if (all(any(row["viewable"] for row in rows) for rows in receipt["windows"].values())
                    and all(m["exact_source"] and m["duration_four_seconds"] and m["paused"]
                            for m in media.values())):
                    break
                time.sleep(.05)
            receipt["sdl_child_identity"] = sdl_identity
            print("JWM_STOCK_WINDOW_CONTROL " + json.dumps(receipt, sort_keys=True), flush=True)
            # A competing process cannot satisfy the target gate, even if its
            # class happens to be identical. Never broaden the original lookup.
            assert receipt.get("tree_available") and not receipt.get("omitted")
            selected = {}
            for label, expected in (("competitor", "jwm-player-competitor"),
                                    ("target", "jwm-player")):
                rows = [row for row in receipt["windows"][label] if row["viewable"]]
                assert len(rows) == 1 and rows[0]["exact_pid_start"]
                # Baseline only records the known stock mismatch; treatment
                # must match the exact intended instance for each child.
                if sdl_identity:
                    assert rows[0]["classes"] and rows[0]["classes"][0] == expected
                selected[label] = rows[0]["xid"]
                assert receipt["media"][label]["exact_source"]
                assert receipt["media"][label]["duration_four_seconds"]
                assert receipt["media"][label]["paused"]
            assert selected["target"] != selected["competitor"]
            if sdl_identity:
                print("PASS stock mpv exact independent X11 instance and source", flush=True)
            return receipt
        finally:
            for process, _ in processes.values():
                if process.poll() is None:
                    process.terminate()
            for process, _ in processes.values():
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)


def compare_stock_controls(baseline, treatment):
    for label in ("target", "competitor"):
        old = baseline["media"][label]["vo"]
        new = treatment["media"][label]["vo"]
        # Do not attribute an output switch to the class variable.
        assert old is not None and old != "other" and old == new, (label, old, new)
        if old == "sdl":
            expected = "jwm-player" if label == "target" else "jwm-player-competitor"
            rows = [r for r in treatment["windows"][label] if r["viewable"]]
            assert len(rows) == 1 and rows[0]["classes"] == [expected, expected]


class IdentityContracts(unittest.TestCase):
    def test_class_categories_and_pid(self):
        self.assertEqual(properties('_NET_WM_PID = 42\nWM_CLASS = "jwm-player", "mpv"\n'),
                         (42, ["jwm-player", "mpv"]))
        self.assertEqual(properties('WM_CLASS = "private", "MPV"'), (None, ["other", "MPV"]))
        self.assertEqual(properties('WM_CLASS = "private\\\"escaped", "mpv"'), (None, None))

    def test_window_tree_cap_and_process_start(self):
        tree = "xwininfo: Window id: 0x1 (the root window)\n  0x0 (none)\n"
        tree += "\n".join(f" 0x{i:x} private" for i in range(2, 31))
        self.assertEqual(window_ids(tree), (list(range(2, 26)), 5))
        start = process_start(os.getpid())
        self.assertGreater(start, 0)
        self.assertEqual(start, process_start(os.getpid()))

    def test_stock_comparison_rejects_renderer_switch_and_wrong_sdl_class(self):
        def receipt(vo, target, competitor):
            return {"media": {label: {"vo": vo} for label in ("target", "competitor")},
                    "windows": {label: [{"viewable": True, "classes": [value, value]}]
                                for label, value in (("target", target), ("competitor", competitor))}}
        old = receipt("sdl", "mpv", "mpv")
        correct = receipt("sdl", "jwm-player", "jwm-player-competitor")
        compare_stock_controls(old, correct)
        for wrong in (receipt("gpu", "jwm-player", "jwm-player-competitor"),
                      receipt("sdl", "mpv", "jwm-player-competitor"),
                      receipt("sdl", "jwm-player", "jwm-player")):
            with self.assertRaises(AssertionError):
                compare_stock_controls(old, wrong)

    def test_reply_exact_request_and_bounded_data(self):
        import io
        self.assertEqual(reply(io.BytesIO(b'{"request_id":2,"data":"other"}\n'
                                         b'{"request_id":1,"error":"success","data":"gpu"}\n'), 1), "gpu")
        self.assertIsNone(reply(io.BytesIO(b'{"request_id":1,"error":"failure","data":"gpu"}\n'), 1))
        self.assertIsNone(reply(io.BytesIO(b'{"request_id":true,"error":"success","data":"gpu"}\n'), 1))
        self.assertIsNone(reply(io.BytesIO(b"x" * 65537 + b"\n"), 1))


if __name__ == "__main__":
    import sys
    if sys.argv[1:] == ["--stock"]:
        baseline = run_stock(False)
        treatment = run_stock(True)
        compare_stock_controls(baseline, treatment)
        print("PASS stock mpv class control preserves the selected video backend", flush=True)
    else:
        unittest.main()
