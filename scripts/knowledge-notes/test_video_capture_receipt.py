import os
from pathlib import Path
import socket
import tempfile
import unittest

from video_capture_receipt import captured_note_uri, inspect_capture_launch


class CaptureReceipt(unittest.TestCase):
    def test_exact_single_citation_in_live_caret(self):
        original = "甲 乙".encode()
        at = len("甲 ".encode())
        seed = "jwm-knowledge:excerpt/" + "a" * 32
        actual = "jwm-knowledge:excerpt/" + "b" * 32
        inserted = f"[来源]({actual})".encode()
        saved = original[:at] + inserted + original[at:]
        self.assertEqual(captured_note_uri(saved, original, at, seed), actual)
        for wrong in (saved + inserted, original, saved.replace("甲".encode(), b"edited"),
                      saved.replace(actual.encode(), seed.encode()), inserted + original):
            with self.assertRaises(ValueError):
                captured_note_uri(wrong, original, at, seed)

    def test_exact_launch_source_and_parent(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "jwm-video"
            binary.touch()
            fixture_file = root / "selected.mkv"
            fixture_file.write_bytes(b"selected")
            source = fixture_file.stat()
            fixture = dict(source=fixture_file, source_device=source.st_dev,
                           source_inode=source.st_ino, source_size=source.st_size)
            proc = root / "42"
            (proc / "fd").mkdir(parents=True)
            (proc / "exe").symlink_to(binary)
            (proc / "status").write_text("Name:\tjwm-video\nPPid:\t21\n")
            argv = [b"jwm-video", b"--knowledge-capture", b"4", b"5", b"ab"*56, b"--",
                    os.fsencode(fixture_file)]
            (proc / "cmdline").write_bytes(b"\0".join(argv) + b"\0")
            caller, reply = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
            with caller, reply:
                (proc / "fd" / "4").symlink_to(f"/proc/self/fd/{reply.fileno()}")
                (proc / "fd" / "5").symlink_to(fixture_file)
                self.assertEqual(inspect_capture_launch(42, 21, binary, fixture, root)["source_inode"], source.st_ino)
                with self.assertRaises(ValueError):
                    inspect_capture_launch(42, 22, binary, fixture, root)
                clone = root / "cloned.mkv"
                clone.write_bytes(fixture_file.read_bytes())
                (proc / "fd" / "5").unlink()
                (proc / "fd" / "5").symlink_to(clone)
                with self.assertRaises(ValueError):
                    inspect_capture_launch(42, 21, binary, fixture, root)
