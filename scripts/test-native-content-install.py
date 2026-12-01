#!/usr/bin/env python3
"""Build and activate the optional GTK media apps in a private user install."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
APPS = {"org.jwm.ImageViewer", "org.jwm.Notes", "org.jwm.Music", "org.jwm.Video"}


def visible_window(name):
    found = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--name", name],
        capture_output=True, text=True, timeout=2,
    )
    return found.stdout.splitlines()[0] if found.returncode == 0 and found.stdout else None


def verify_session(applications, clip):
    subprocess.run(["gio", "launch", applications / "org.jwm.Music.desktop"], check=True, timeout=12)
    subprocess.run(["gio", "launch", applications / "org.jwm.Video.desktop", clip], check=True, timeout=12)
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        music = visible_window("JWM Music")
        video = visible_window("JWM Video")
        if music and video:
            rgb = subprocess.check_output(
                ["import", "-window", video, "-resize", "32x32!", "-depth", "8", "rgb:-"],
                timeout=5,
            )
            green_pixels = sum(
                g > 150 and r < 100 and b < 130
                for r, g, b in zip(rgb[::3], rgb[1::3], rgb[2::3])
            )
            if green_pixels > 100:
                print("PASS installed Music window and Video GIO file-open with decoded pixels")
                return
        time.sleep(.075)
    raise RuntimeError("Installed media apps did not show the expected content")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    parser.add_argument("--owned-session", nargs=2, type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.owned_session:
        if (os.environ.get("JWM_TEST_CONTENT_INSTALL_OWNED") != "1"
                or not os.environ.get("DBUS_SESSION_BUS_ADDRESS")
                or not os.environ.get("DISPLAY")):
            parser.error("desktop validation requires a private display and bus")
        verify_session(*args.owned_session)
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
            check=True, env=env, timeout=35,
        )


if __name__ == "__main__":
    main()
