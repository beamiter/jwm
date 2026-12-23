#!/usr/bin/env python3
"""Isolated lifecycle controls: mocked GIO/D-Bus/X11, real owned child PIDfds."""
import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "native_install", Path(__file__).with_name("test-native-content-install.py"))
install = importlib.util.module_from_spec(spec)
spec.loader.exec_module(install)


class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        root = Path(self.temporary.name)
        self.applications = root / "data/applications"
        self.applications.mkdir(parents=True)
        self.bins = root / ".local/bin"
        self.bins.mkdir(parents=True)
        self.clip = root / "green video.mp4"
        self.clip.touch()
        for kind in install.PLAYER_NAMES:
            shutil.copy2(shutil.which("sleep"), self.bins / f"jwm-{kind}")
        self.children = {}
        self.owners = {}
        self.quit_calls = []
        self.launch_calls = []
        self.timers = []
        self.launch_failure = False
        self.wrong_window = False
        self.pixel_failure = False
        self.wrong_executable = False
        self.preexisting = False
        for name, replacement in (("dbus_call", self.bus_call),
                                  ("visible_window", self.visible_window)):
            p = patch.object(install, name, side_effect=replacement)
            p.start()
            self.addCleanup(p.stop)
        for name, replacement in (("run", self.run_command),
                                  ("check_output", self.command_output)):
            p = patch.object(install.subprocess, name, side_effect=replacement)
            p.start()
            self.addCleanup(p.stop)

    def tearDown(self):
        for timer in self.timers:
            timer.join()
        for child in self.children.values():
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=2)
        self.temporary.cleanup()

    def launch(self, kind):
        program = (Path(shutil.which("sleep")) if self.wrong_executable
                   else self.bins / f"jwm-{kind}")
        child = subprocess.Popen([program, "30"])
        self.children[kind] = child
        self.owners[kind] = f":1.{len(self.children) + 1}"
        return child

    def bus_call(self, destination, path, method, deadline, *args):
        self.assertGreater(deadline, time.monotonic())
        if method == install.DBUS + ".GetNameOwner":
            kind = next(k for k, (_, name) in install.PLAYER_NAMES.items() if name == args[0])
            if self.preexisting and kind == "music":
                return "(':1.99',)"
            if kind not in self.owners:
                raise subprocess.CalledProcessError(
                    1, "fixture", stderr="org.freedesktop.DBus.Error.NameHasNoOwner")
            return f"('{self.owners[kind]}',)"
        if method == install.DBUS + ".GetConnectionUnixProcessID":
            kind = next(k for k, name in self.owners.items() if name == args[0])
            return f"(uint32 {self.children[kind].pid},)"
        self.assertEqual(method, install.MPRIS + ".Quit")
        kind = next(k for k, name in self.owners.items() if name == destination)
        self.quit_calls.append(kind)
        timer = threading.Timer(.08, self.children[kind].terminate)
        self.timers.append(timer)
        timer.start()
        return "()"

    def visible_window(self, title, deadline):
        kind = next(k for k, (label, _) in install.PLAYER_NAMES.items() if label == title)
        return {"music": "123", "video": "456"}[kind] if kind in self.children else None

    def run_command(self, args, **kwargs):
        self.assertEqual(args[:2], ["gio", "launch"])
        kind = "music" if args[2].name == "org.jwm.Music.desktop" else "video"
        self.launch_calls.append(kind)
        if kind == "video" and self.launch_failure:
            raise subprocess.CalledProcessError(17, args)
        self.launch(kind)
        return subprocess.CompletedProcess(args, 0)

    def command_output(self, args, **kwargs):
        if args[:2] == ["xdotool", "getwindowpid"]:
            kind = "music" if args[2] == "123" else "video"
            return str(self.children["music" if self.wrong_window else kind].pid)
        self.assertEqual(args[:2], ["import", "-window"])
        if self.pixel_failure:
            raise subprocess.CalledProcessError(19, args)
        return bytes([40, 207, 80]) * 1024

    def verify(self):
        install.verify_session(self.applications, self.clip)

    def test_both_owned_players_exit_before_return(self):
        started = time.monotonic()
        self.verify()
        self.assertEqual(self.launch_calls, ["music", "video"])
        self.assertEqual(self.quit_calls, ["music", "video"])
        self.assertTrue(all(child.poll() is not None for child in self.children.values()))
        self.assertGreaterEqual(time.monotonic() - started, .075)

    def test_partial_launch_preserves_original_failure(self):
        self.launch_failure = True
        with self.assertRaises(subprocess.CalledProcessError) as error:
            self.verify()
        self.assertEqual(error.exception.returncode, 17)
        self.assertEqual(self.quit_calls, ["music"])
        self.assertIsNotNone(self.children["music"].poll())

    def test_capture_failure_closes_both(self):
        self.pixel_failure = True
        with self.assertRaises(subprocess.CalledProcessError) as error:
            self.verify()
        self.assertEqual(error.exception.returncode, 19)
        self.assertEqual(self.quit_calls, ["music", "video"])

    def test_wrong_window_owner_never_becomes_pixel_success(self):
        self.wrong_window = True
        with self.assertRaisesRegex(RuntimeError, "window and private bus owner differ"):
            self.verify()
        self.assertEqual(self.quit_calls, ["music", "video"])

    def test_wrong_executable_not_quit(self):
        self.wrong_executable = True
        with self.assertRaisesRegex(RuntimeError, "not the installed fixture"):
            self.verify()
        self.assertEqual(self.quit_calls, [])

    def test_preexisting_owner_no_launch_or_quit(self):
        self.preexisting = True
        with self.assertRaisesRegex(RuntimeError, "was not empty"):
            self.verify()
        self.assertEqual(self.launch_calls, [])
        self.assertEqual(self.quit_calls, [])

    def test_owner_change_refuses_quit(self):
        self.launch("music")
        name = install.PLAYER_NAMES["music"][1]
        player = install.claim_player(name, self.bins / "jwm-music", time.monotonic()+1)
        try:
            self.owners["music"] = ":1.98"
            with self.assertRaisesRegex(RuntimeError, "owner changed"):
                player.quit(time.monotonic()+1)
            self.assertEqual(self.quit_calls, [])
            with self.assertRaises(TimeoutError):
                player.wait(time.monotonic()+.03)
        finally:
            player.close()


if __name__ == "__main__":
    unittest.main()
