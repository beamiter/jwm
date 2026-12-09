"""Owned-window portion of the real X11 Notes round-trip witness."""
from dataclasses import dataclass
from pathlib import Path
import subprocess
import time


@dataclass(frozen=True)
class SaveObservation:
    edit_sent_ns: int
    save_sent_ns: int
    exact_bytes_seen_ns: int

    @property
    def predates_autosave(self) -> bool:
        return self.exact_bytes_seen_ns - self.edit_sent_ns < 700_000_000


def xdotool(*args: str) -> str:
    return subprocess.run(
        ["xdotool", *args], check=True, capture_output=True, text=True, timeout=3
    ).stdout.strip()


def send_key(window: str, *keys: str) -> None:
    if xdotool("getwindowfocus") != window:
        raise RuntimeError("owned Notes window lost focus")
    xdotool("key", "--clearmodifiers", *keys)


def persist_before_follow(
    window: str, note: Path, initial: bytes, expected: bytes, edit, *, timeout: float = 5
) -> SaveObservation:
    """Prove persistence before following; report a shortcut only if distinguishable."""
    if expected == initial or note.read_bytes() != initial:
        raise ValueError("expected exact, changed fixture bytes")
    if xdotool("getwindowfocus") != window:
        raise RuntimeError("owned Notes window lost focus")
    edit_sent = time.monotonic_ns()
    edit()
    save_sent = time.monotonic_ns()
    send_key(window, "ctrl+s")
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if note.read_bytes() == expected:
            return SaveObservation(edit_sent, save_sent, time.monotonic_ns())
        time.sleep(0.015)
    raise RuntimeError("exact edited note bytes were not persisted")


def follow_citation(window: str) -> None:
    """Caller must first observe the caret inside the genuine saved link."""
    send_key(window, "ctrl+Return")
