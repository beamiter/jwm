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


def raise_owned_window(window, expected_pid, owner, *, driver=xdotool):
    """Direct focus is not a stack raise on the private Xvfb desktop."""
    if owner(window) != expected_pid:
        raise RuntimeError("window owner changed before foreground activation")
    driver("windowraise", window)
    driver("windowfocus", "--sync", window)
    if owner(window) != expected_pid or driver("getwindowfocus") != window:
        raise RuntimeError("foreground window does not match the selected process")


def click_owned_center(window, center, expected_pid, owner, *, driver=xdotool, root_witness=None):
    """Deliver exactly one physical click, only to the foreground fixture."""
    if owner(window) != expected_pid or driver("getwindowfocus") != window:
        raise RuntimeError("owned window lost focus before pointer move")
    driver("mousemove", "--window", window, *map(str, center))
    lines = driver("getmouselocation", "--shell").splitlines()
    values = [line.partition("=")[2] for line in lines if line.startswith("WINDOW=")]
    if len(values) != 1 or not values[0].isdigit() or not window.isdigit():
        raise RuntimeError("pointer target could not be witnessed")
    if int(values[0]) != int(window):
        # A client-window resolver can return None (0) on a server with no
        # window manager. Only the real root child and exact client point
        # can independently establish delivery; never infer it from focus.
        if int(values[0]) != 0 or root_witness is None or not root_witness(window, center):
            raise RuntimeError(f"pointer target {values[0]} is not the expected window {window}")
    if owner(window) != expected_pid or driver("getwindowfocus") != window:
        raise RuntimeError("owned window changed after pointer move")
    driver("click", "1")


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
