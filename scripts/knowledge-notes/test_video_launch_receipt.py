import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from video_launch_receipt import (
    PrerollEvidence, inspect_launch, verify_fresh_player, verify_player_state, verify_selected_tracks,
)


class VideoLaunchReceiptTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.proc = self.root / "proc"
        self.pid = 17
        self.process = self.proc / str(self.pid)
        (self.process / "fd").mkdir(parents=True)
        self.binary = self.root / "jwm-video"
        self.binary.touch()
        (self.process / "exe").symlink_to(self.binary)
        self.original = self.root / "片段 [A-B].mkv"
        self.original.write_bytes(b"fixture")
        source = self.original.stat()
        self.fd = self.process / "fd" / "7"
        self.fd.symlink_to(self.original)
        self.fixture = {
            "source": str(self.original), "source_inode": source.st_ino, "source_device": source.st_dev,
            "source_size": source.st_size, "start_ns": 1_200_000_000, "end_ns": 2_200_000_000,
            "audio_ordinal": 1, "subtitle_ordinal": 1,
        }
        self.anchor = {
            "version": 1,
            "timeline": {"duration_ns": 4_000_000_000, "audio_tracks": 2, "subtitle_tracks": 2},
            "selection": {"range": {"start_ns": 1_200_000_000, "end_ns": 2_200_000_000}},
            "tracks": {"audio": 1, "subtitles": 1},
            "play_in_video": True,
        }

    def command(self, opcode=b"--knowledge-media"):
        (self.process / "cmdline").write_bytes(b"\0".join([
            os.fsencode(self.binary), opcode, b"7", b"a1" * 56,
            json.dumps(self.anchor).encode(), b"--", os.fsencode(self.original), b""
        ]))

    def check(self):
        return inspect_launch(self.pid, self.binary, self.fixture, self.proc)

    def test_accepts_verified_video_and_exact_embedded_tracks(self):
        self.command()
        self.assertEqual(self.check().subtitle_ordinal, 1)
        self.assertEqual(self.check().start_ns, 1_200_000_000)

    def test_both_process_and_dbus_connection_must_be_fresh(self):
        closed = [(17, ":1.12"), (23, ":1.17")]
        verify_fresh_player(31, ":1.22", closed)
        for pid, owner in ((17, ":1.22"), (23, ":1.22"), (31, ":1.12"), (31, ":1.17"),
                           (0, ":1.22"), (31, "org.mpris.MediaPlayer2.jwm_video")):
            with self.subTest(pid=pid, owner=owner), self.assertRaises(ValueError):
                verify_fresh_player(pid, owner, closed)

    def test_identical_playback_status_from_original_process_is_not_evidence(self):
        self.command()
        launch = self.check()
        status = {"Position": 1_200_000, "PlaybackStatus": "Paused"}
        with self.assertRaisesRegex(ValueError, "not the newly mapped"):
            verify_player_state(launch, self.pid + 1, status)
        self.assertEqual(verify_player_state(launch, self.pid, status)["position_us"], 1_200_000)
        for change in ({"Position": 1_199_999}, {"PlaybackStatus": "Playing"}):
            with self.assertRaisesRegex(ValueError, "exact saved A"):
                verify_player_state(launch, self.pid, status | change)

    def test_preroll_evidence_is_owned_redacted_and_bounded(self):
        self.command()
        launch = self.check()
        record = PrerollEvidence()
        record.observe(launch, self.pid + 1, {"Position": 123}, 0)
        self.assertEqual(record.report()["observations"], 0)
        record.observe(launch, self.pid, {"PlaybackStatus": "private string", "Position": True}, 1)
        record.observe(launch, self.pid, {"PlaybackStatus": "private string", "Position": True}, 2)
        for position in range(32):
            record.observe(launch, self.pid, {"PlaybackStatus": "Paused", "Position": position}, 3)
        report = record.report()
        self.assertEqual(report["observations"], 34)
        self.assertEqual(len(report["first_transitions"]), record.LIMIT)
        self.assertEqual(report["omitted_transitions"], 33 - record.LIMIT)
        self.assertEqual(report["last_transition"]["position_us"], 31)
        self.assertEqual(report["last_transition"]["expected_position_us"], 1_200_000)
        self.assertIsNone(report["first_transitions"][0]["status"])
        self.assertIsNone(report["first_transitions"][0]["position_us"])
        self.assertNotIn("private string", json.dumps(report))

    def test_actual_track_state_is_required_separately_from_launch(self):
        self.command()
        launch = self.check()
        rows = [("Audio track", "Track 2: Tone 880 · en"), ("Subtitle track", "Track 2: Saved evidence")]
        self.assertEqual(verify_selected_tracks(rows, launch), dict(rows))
        for alternatives in (
            rows[:1],
            rows + rows[:1],
            [("Audio track", "Track 1: Tone 880"), rows[1]],
            [rows[0], ("Subtitle track", "No active track")],
            [("Audio track", "Track 2: Tone 440"), rows[1]],
        ):
            with self.assertRaisesRegex(ValueError, "Video did not select"):
                verify_selected_tracks(alternatives, launch)

    def test_rejects_unverified_argv_and_wrong_end_or_track(self):
        self.command(opcode=b"--inspect-knowledge-media")
        with self.assertRaisesRegex(ValueError, "protocol"):
            self.check()
        self.anchor["tracks"]["audio"] = 0
        self.command()
        with self.assertRaisesRegex(ValueError, "interval and embedded"):
            self.check()

    def test_rejects_same_name_byte_identical_clone_and_different_binary(self):
        self.command()
        claimed = self.root / "outside.mkv"
        self.original.rename(claimed)
        self.original.write_bytes(claimed.read_bytes())
        with self.assertRaisesRegex(ValueError, "source inode"):
            self.check()
        fake = self.root / "jwm-player"
        fake.touch()
        (self.process / "exe").unlink()
        (self.process / "exe").symlink_to(fake)
        with self.assertRaisesRegex(ValueError, "different executable"):
            self.check()


if __name__ == "__main__":
    unittest.main()
