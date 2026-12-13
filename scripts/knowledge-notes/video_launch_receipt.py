"""Validate the canonical Video launch in an owned native round-trip fixture."""
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re


@dataclass(frozen=True)
class VideoLaunch:
    pid: int
    inode: int
    device: int
    size: int
    start_ns: int
    end_ns: int
    audio_ordinal: int
    subtitle_ordinal: int


def inspect_launch(pid, binary, fixture, proc=Path("/proc")):
    """Read only the already-discovered Video process from the private display."""
    if not isinstance(pid, int) or pid <= 0:
        raise ValueError("Video window has no process witness")
    process = proc / str(pid)
    try:
        if (process / "exe").resolve(strict=True) != binary:
            raise ValueError("citation opened a different executable")
        argv = (process / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        if (len(argv) != 7 or argv[1] != b"--knowledge-media" or argv[5] != b"--" or
            argv[6] != os.fsencode(fixture["source"]) or not re.fullmatch(rb"[0-9a-f]{112}", argv[3]) or
            not re.fullmatch(rb"[0-9]{1,10}", argv[2]) or int(argv[2]) < 3):
            raise ValueError("citation did not use the positional verified-file protocol")
        doc = json.loads(argv[4])
        expected = {
            "version": 1,
            "timeline": {"duration_ns": 4_000_000_000, "audio_tracks": 2, "subtitle_tracks": 2},
            "selection": {"range": {"start_ns": fixture["start_ns"], "end_ns": fixture["end_ns"]}},
            "tracks": {"audio": fixture["audio_ordinal"], "subtitles": fixture["subtitle_ordinal"]},
            "play_in_video": True,
        }
        if doc != expected:
            raise ValueError("citation did not carry the exact saved interval and embedded ordinals")
        fd = (process / "fd" / os.fsdecode(argv[2])).stat()
    except FileNotFoundError as error:
        raise ValueError("Video process or verified descriptor vanished") from error
    if (fd.st_dev, fd.st_ino, fd.st_size) != (
        fixture["source_device"], fixture["source_inode"], fixture["source_size"]
    ):
        raise ValueError("citation did not retain the exact source inode")
    return VideoLaunch(pid, fd.st_ino, fd.st_dev, fd.st_size, fixture["start_ns"], fixture["end_ns"],
                       fixture["audio_ordinal"], fixture["subtitle_ordinal"])



class PrerollEvidence:
    """Bounded, in-memory samples from the already verified private player."""
    LIMIT = 16

    def __init__(self):
        self.samples = []
        self.observations = 0
        self.omitted_transitions = 0
        self.last = None

    def observe(self, launch, owner_pid, properties, elapsed_ms):
        if owner_pid != launch.pid:
            return
        status = properties.get("PlaybackStatus")
        position = properties.get("Position")
        state = (status if status in ("Stopped", "Paused", "Playing") else None,
                 position if type(position) is int and -(1 << 63) <= position < 1 << 63 else None)
        self.observations += 1
        if self.last is not None and state == (
            self.last["status"], self.last["position_us"]
        ):
            return
        self.last = {
            "elapsed_ms": elapsed_ms,
            "status": state[0],
            "position_us": state[1],
            "expected_position_us": launch.start_ns // 1_000,
        }
        if len(self.samples) < self.LIMIT:
            self.samples.append(self.last)
        else:
            self.omitted_transitions += 1

    def report(self):
        return {
            "observations": self.observations,
            "first_transitions": self.samples,
            "omitted_transitions": self.omitted_transitions,
            "last_transition": self.last,
        }


def verify_fresh_player(pid, owner, closed_players):
    """X11 may recycle an XID after a window closes. Check the process and bus connection."""
    if type(pid) is not int or pid <= 0 or not isinstance(owner, str) or not owner.startswith(":"):
        raise ValueError("Video needs a process and a unique D-Bus owner")
    if any(pid == old_pid or owner == old_owner for old_pid, old_owner in closed_players):
        raise ValueError("Video reused a previous player process or D-Bus connection")


def verify_player_state(launch, owner_pid, properties):
    """MPRIS must attest this window's process, not a still-playing original."""
    if owner_pid != launch.pid:
        raise ValueError("MPRIS owner is not the newly mapped Video process")
    if (properties.get("PlaybackStatus") != "Paused" or
        properties.get("Position") != launch.start_ns // 1_000):
        raise ValueError("Video has not prerolled paused at the exact saved A position")
    return {
        "position_us": properties["Position"],
        "status": properties["PlaybackStatus"],
        "mpris_owner_pid": owner_pid,
    }



def verify_selected_tracks(controls, launch):
    """Require the engine-selected label at the requested ordinal for each track."""
    selected = {}
    for name, ordinal, title in (
        ("Audio track", launch.audio_ordinal, "Tone 880"),
        ("Subtitle track", launch.subtitle_ordinal, "Saved evidence"),
    ):
        observed = [description for label, description in controls if label == name]
        expected = f"Track {ordinal + 1}: {title}"
        if len(observed) != 1 or observed[0].partition(" · ")[0] != expected:
            raise ValueError(f"Video did not select {name} {expected!r}: {observed!r}")
        selected[name] = observed[0]
    return selected
