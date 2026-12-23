#!/usr/bin/env python3
"""Build and activate the optional GTK media apps in a private user install."""

import argparse
import os
import re
import select
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
APPS = {"org.jwm.ImageViewer", "org.jwm.Notes", "org.jwm.Music", "org.jwm.Video"}


PLAYER_NAMES = {
    "music": ("JWM Music", "org.mpris.MediaPlayer2.jwm_music"),
    "video": ("JWM Video", "org.mpris.MediaPlayer2.jwm_video"),
}
DBUS = "org.freedesktop.DBus"
MPRIS = "org.mpris.MediaPlayer2"


def bounded_timeout(deadline, maximum):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("Owned media session deadline expired")
    return min(remaining, maximum)


def dbus_call(destination, path, method, deadline, *args):
    return subprocess.run(
        ["gdbus", "call", "--session", "--dest", destination,
         "--object-path", path, "--method", method, *args],
        capture_output=True, text=True, check=True,
        timeout=bounded_timeout(deadline, 2),
    ).stdout.strip()


def owner(name, deadline):
    try:
        value = dbus_call(DBUS, "/org/freedesktop/DBus",
                          DBUS + ".GetNameOwner", deadline, name)
    except subprocess.CalledProcessError as error:
        if "org.freedesktop.DBus.Error.NameHasNoOwner" in error.stderr:
            return None
        raise
    result = re.fullmatch(r"\('(:[0-9]+\.[0-9]+)',\)", value)
    if not result:
        raise RuntimeError("Invalid private bus owner reply")
    return result[1]


class OwnedPlayer:
    def __init__(self, name, bus_owner, pid, pidfd):
        self.name = name
        self.bus_owner = bus_owner
        self.pid = pid
        self.pidfd = pidfd
        self.poller = select.poll()
        self.poller.register(pidfd, select.POLLIN)

    def exited(self):
        return bool(self.poller.poll(0))

    def quit(self, deadline):
        if self.exited():
            return
        if owner(self.name, deadline) != self.bus_owner:
            raise RuntimeError("Media service owner changed before Quit")
        # The unique connection cannot be reassigned to a replacement player.
        dbus_call(self.bus_owner, "/org/mpris/MediaPlayer2", MPRIS + ".Quit", deadline)

    def wait(self, deadline):
        if not self.exited() and not self.poller.poll(
                max(1, int(bounded_timeout(deadline, 8) * 1000))):
            raise TimeoutError("Owned media process did not exit after Quit")

    def close(self):
        os.close(self.pidfd)


def claim_player(name, executable, deadline):
    bus_owner = owner(name, deadline)
    if bus_owner is None:
        return None
    value = dbus_call(DBUS, "/org/freedesktop/DBus",
                      DBUS + ".GetConnectionUnixProcessID", deadline, bus_owner)
    result = re.fullmatch(r"\(uint32 ([1-9][0-9]*),\)", value)
    if not result:
        raise RuntimeError("Invalid private bus PID reply")
    pid = int(result[1])
    pidfd = os.pidfd_open(pid)
    try:
        player = OwnedPlayer(name, bus_owner, pid, pidfd)
        if (player.exited()
                or not os.path.samefile(f"/proc/{pid}/exe", executable)
                or owner(name, deadline) != bus_owner
                or player.exited()):
            raise RuntimeError("Media player is not the installed fixture executable")
        return player
    except BaseException:
        os.close(pidfd)
        raise


def visible_window(name, deadline):
    found = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--name", name],
        capture_output=True, text=True, timeout=bounded_timeout(deadline, 2),
    )
    windows = found.stdout.splitlines() if found.returncode == 0 else []
    if len(windows) > 1:
        raise RuntimeError("More than one matching private media window")
    return windows[0] if windows else None


def verify_window_owner(window, player, deadline):
    value = subprocess.check_output(
        ["xdotool", "getwindowpid", window], text=True,
        timeout=bounded_timeout(deadline, 2),
    ).strip()
    if (value != str(player.pid) or player.exited()
            or owner(player.name, deadline) != player.bus_owner):
        raise RuntimeError("Media window and private bus owner differ")


def close_players(attempted, players, bins):
    # Leave enough time to find a late MPRIS registration after partial launch,
    # then request both exits before waiting for their asynchronous shutdowns.
    deadline = time.monotonic() + 8
    discover = min(deadline, time.monotonic() + 2)
    errors = []
    pending = [kind for kind in attempted if kind not in players]
    while pending and time.monotonic() < discover:
        for kind in pending[:]:
            try:
                player = claim_player(PLAYER_NAMES[kind][1], bins / f"jwm-{kind}", discover)
                if player is not None:
                    players[kind] = player
                    pending.remove(kind)
            except Exception as error:
                errors.append(error)
                pending.remove(kind)
        if pending:
            time.sleep(.05)
    errors.extend(RuntimeError(f"No owned MPRIS registration for attempted {kind} launch")
                  for kind in pending)
    for player in players.values():
        try:
            player.quit(deadline)
        except Exception as error:
            errors.append(error)
    for player in players.values():
        try:
            player.wait(deadline)
        except Exception as error:
            errors.append(error)
        finally:
            player.close()
    if errors:
        raise ExceptionGroup("Private media app cleanup failed", errors)
    print("PASS owned installed media apps exited before private session teardown", flush=True)


def verify_session(applications, clip):
    bins = applications.parent.parent / ".local/bin"
    attempted = []
    players = {}
    deadline = time.monotonic() + 35
    # Do not send Quit to any pre-existing connection, even on a private bus.
    for title, name in PLAYER_NAMES.values():
        if owner(name, deadline) is not None or visible_window(title, deadline):
            raise RuntimeError("Private media session was not empty")
    try:
        for kind, desktop, files in (
                ("music", "org.jwm.Music.desktop", ()),
                ("video", "org.jwm.Video.desktop", (clip,))):
            attempted.append(kind)
            subprocess.run(["gio", "launch", applications / desktop, *files],
                           check=True, timeout=bounded_timeout(deadline, 12))
        deadline = min(deadline, time.monotonic() + 12)
        while time.monotonic() < deadline:
            windows = {kind: visible_window(title, deadline)
                       for kind, (title, _) in PLAYER_NAMES.items()}
            if all(windows.values()):
                for kind, (_, name) in PLAYER_NAMES.items():
                    if kind not in players:
                        player = claim_player(name, bins / f"jwm-{kind}", deadline)
                        if player is not None:
                            players[kind] = player
                if set(players) == set(PLAYER_NAMES):
                    for kind, window in windows.items():
                        verify_window_owner(window, players[kind], deadline)
                    rgb = subprocess.check_output(
                        ["import", "-window", windows["video"], "-resize", "32x32!", "-depth", "8", "rgb:-"],
                        timeout=bounded_timeout(deadline, 5),
                    )
                    green_pixels = sum(
                        g > 150 and r < 100 and b < 130
                        for r, g, b in zip(rgb[::3], rgb[1::3], rgb[2::3])
                    )
                    if green_pixels > 100:
                        if time.monotonic() >= deadline:
                            raise TimeoutError("Installed media pixel deadline expired")
                        for kind, window in windows.items():
                            verify_window_owner(window, players[kind], deadline)
                        print("PASS installed Music window and Video GIO file-open with decoded pixels")
                        break
            time.sleep(.075)
        else:
            raise RuntimeError("Installed media apps did not show the expected content")
    except BaseException as original:
        try:
            close_players(attempted, players, bins)
        except Exception as cleanup:
            # Keep the original acceptance failure as the main exception.
            raise original from cleanup
        raise
    else:
        close_players(attempted, players, bins)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    parser.add_argument("--owned-session", nargs=2, type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.owned_session:
        applications, clip = (path.resolve(strict=True) for path in args.owned_session)
        home = applications.parent.parent
        runtime = Path(os.environ.get("XDG_RUNTIME_DIR", "/")).resolve()
        if (os.environ.get("JWM_TEST_CONTENT_INSTALL_OWNED") != "1"
                or not os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").startswith("unix:")
                or not re.fullmatch(r":[0-9]+(?:\.[0-9]+)?", os.environ.get("DISPLAY", ""))
                or applications != home / "data/applications"
                or home != Path(os.environ.get("HOME", "/")).resolve()
                or home.name != "home with spaces"
                or not home.parent.name.startswith("jwm-content-install-")
                or runtime != home.parent / "runtime"
                or clip.parent != home.parent
                or home.parent.stat().st_mode & 0o077
                or runtime.stat().st_mode & 0o077):
            parser.error("desktop validation requires a private fixture, display and bus")
        verify_session(applications, clip)
        return
    with tempfile.TemporaryDirectory(prefix="jwm-content-install-") as temporary:
        scratch = Path(temporary)
        home = scratch / "home with spaces"
        home.mkdir()
        runtime = scratch / "runtime"
        runtime.mkdir(mode=0o700)
        env = {
            **os.environ,
            "HOME": str(home),
            "XDG_DATA_HOME": str(home / "data"),
            "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_STATE_HOME": str(home / "state"),
            "XDG_CACHE_HOME": str(home / "cache"),
            "XDG_RUNTIME_DIR": str(runtime),
            "CARGO_TARGET_DIR": str(args.target_dir.resolve()),
            "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
            "GIO_USE_VFS": "local",
            "GTK_A11Y": "none",
            "GDK_BACKEND": "x11",
            "JWM_TEST_CONTENT_INSTALL_OWNED": "1",
        }
        for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY", "DBUS_SESSION_BUS_ADDRESS",
                     "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE", "PULSE_SERVER", "PIPEWIRE_REMOTE"):
            env.pop(name, None)
        subprocess.run(
            ["bash", ROOT / "scripts/install-native-apps.sh", "--with-media", "--debug"],
            env=env, check=True, timeout=480,
        )
        bins = home / ".local/bin"
        for name in ("jwm-image-viewer", "jwm-notes", "jwm-music", "jwm-music-library", "jwm-video"):
            assert os.access(bins / name, os.X_OK), name
        applications = home / "data/applications"
        desktops = sorted(applications.glob("org.jwm.*.desktop"))
        assert {path.stem for path in desktops} == APPS
        subprocess.run(["desktop-file-validate", *desktops], check=True, env=env)
        mime_config = (home / "config/jwm-mimeapps.list").read_text()
        assert "org.jwm.ImageViewer.desktop" in mime_config and "org.jwm.Notes.desktop" in mime_config
        assert "org.jwm.Music.desktop" not in mime_config and "org.jwm.Video.desktop" not in mime_config
        clip = scratch / "green video.mp4"
        subprocess.run(
            ["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
             "color=c=0x28cf50:s=320x180:r=15:d=12", "-c:v", "libx264", "-pix_fmt", "yuv420p", clip],
            check=True, timeout=20, env=env,
        )
        subprocess.run(
            ["xvfb-run", "-a", "-s", "-screen 0 1280x900x24 -nolisten tcp", "dbus-run-session",
             "--", sys.executable, __file__, "--owned-session", applications, clip],
            check=True, env=env, timeout=45,
        )


if __name__ == "__main__":
    main()
