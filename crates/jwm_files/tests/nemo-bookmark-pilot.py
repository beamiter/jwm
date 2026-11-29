#!/usr/bin/env python3
"""Create real Nemo bookmarks and read them from JWM in one disposable profile."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from urllib.parse import unquote_to_bytes, urlsplit


def wait_for(check, label):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.05)
    raise RuntimeError(f"timed out: {label}")


def xdo(*args, env, check=True):
    return subprocess.run(
        ["xdotool", *map(str, args)], env=env, text=True,
        capture_output=True, timeout=5, check=check,
    )


def wait_window(pid, title, env):
    def visible():
        scan = xdo("search", "--all", "--onlyvisible", "--pid", pid, "--name",
                   f"^{title}( - Nemo)?$", env=env, check=False)
        matches = scan.stdout.splitlines() if scan.returncode == 0 else []
        if len(matches) > 1:
            raise RuntimeError(f"ambiguous owned Nemo windows: {matches}")
        if matches and xdo("getwindowpid", matches[0], env=env).stdout.strip() == str(pid):
            return matches[0]
        return None

    return wait_for(visible, "mapped and PID-owned Nemo bookmark source")


def written_paths(path):
    if not path.is_file():
        return []
    data = path.read_bytes()
    valid = []
    for line in data.decode("utf-8").splitlines():
        uri = urlsplit(line.split(" ", 1)[0])
        if uri.scheme != "file" or uri.netloc not in ("", "localhost"):
            raise RuntimeError("unexpected non-local Nemo bookmark")
        valid.append(Path(os.fsdecode(unquote_to_bytes(uri.path))))
    return valid


def add_bookmark(folder, expected, paths, env):
    with subprocess.Popen(["nemo", str(folder)], env=env) as nemo:
        try:
            window = wait_window(nemo.pid, folder.name, env)
            xdo("windowfocus", "--sync", window, env=env)
            if xdo("getwindowfocus", env=env).stdout.strip() != window:
                raise RuntimeError("Nemo fixture did not get X11 input focus")
            xdo("key", "--clearmodifiers", "ctrl+d", env=env)
            wait_for(lambda: written_paths(paths) == expected,
                     "Nemo Ctrl+D writing the exact bookmark file")
        finally:
            if nemo.poll() is None:
                nemo.terminate()
                try:
                    nemo.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    nemo.kill()
                    nemo.wait(timeout=4)


def remove_profile(root, runtime):
    mount = ["findmnt", "--kernel", "--nocanonicalize", "--mountpoint", str(runtime / "doc")]
    for _ in range(50):
        status = subprocess.run(mount, stdout=subprocess.DEVNULL, timeout=2, check=False)
        if status.returncode == 1:
            subprocess.run(["rm", "-rf", "--one-file-system", "--", str(root)],
                           timeout=10, check=True)
            return
        if status.returncode != 0:
            raise RuntimeError("could not check private document portal mount")
        time.sleep(0.1)
    raise RuntimeError("private Nemo fixture document portal did not unmount")


def in_session(test_binary, root):
    env = os.environ.copy()
    if not env.get("DBUS_SESSION_BUS_ADDRESS"):
        raise RuntimeError("private dbus-run-session is required")
    source = root / "xdg_config_home" / "gtk-3.0" / "bookmarks"
    start = root / "start"
    left, right = root / "JWM 素材" / "Assets", root / "Doggy 素材" / "Assets"
    for location, marker in [(start, "neutral.txt"), (left, "from-jwm.txt"),
                             (right, "from-doggy.txt")]:
        location.mkdir(parents=True)
        (location / marker).write_text(marker + "\n", encoding="utf-8")
    if source.exists():
        raise RuntimeError("bookmark writer must start from an empty profile")
    add_bookmark(left, [left], source, env)
    add_bookmark(right, [left, right], source, env)
    before = source.read_bytes()
    print("Nemo X11 bookmark writer: two real Ctrl+D gestures wrote exact same-name folders",
          flush=True)
    subprocess.run(
        [str(test_binary), "wayland_acceptance::native_nemo_bookmark_handoff",
         "--exact", "--ignored", "--nocapture"],
        env=env, check=True, timeout=25,
    )
    if source.read_bytes() != before:
        raise RuntimeError("JWM changed the existing Nemo bookmark file")
    print("Nemo to JWM bookmark migration: shared GTK bookmark bytes stayed unchanged",
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jwm_test_binary", type=lambda p: Path(p).resolve(strict=True))
    parser.add_argument("--private-profile", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    display = os.environ.get("DISPLAY")
    if not display or os.environ.get("JWM_FILE_NEMO_PRIVATE_DISPLAY") != display:
        parser.error("run only inside the explicitly owned Xvfb session")
    if args.private_profile:
        root = args.private_profile
        if (os.environ.get("JWM_FILE_NEMO_PILOT_ROOT") != str(root)
                or os.environ.get("XDG_CONFIG_HOME") != str(root / "xdg_config_home")
                or os.environ.get("HOME") != str(root / "home")):
            parser.error("private profile bootstrap did not match")
        in_session(args.jwm_test_binary, root)
        return

    version = subprocess.check_output(
        ["dpkg-query", "-W", "-f=${Version}", "nemo"], text=True, timeout=5
    ).strip()
    print(f"Nemo bookmark writer package version: {version}", flush=True)
    root = Path(tempfile.mkdtemp(prefix="jwm-nemo-pilot-")).resolve()
    runtime = root / "xdg_runtime_dir"
    try:
        env = os.environ.copy()
        for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "GIO_USE_PORTALS",
                    "GTK_A11Y", "DBUS_SESSION_BUS_ADDRESS"):
            env.pop(key, None)
        for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
                    "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
            path = root / key.lower()
            path.mkdir(mode=0o700)
            env[key] = str(path)
        env.update(GDK_BACKEND="x11", GSK_RENDERER="cairo", GIO_USE_VFS="local",
                   LC_ALL="C.UTF-8", JWM_FILE_NEMO_PILOT_ROOT=str(root))
        subprocess.run(
            ["dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()),
             str(args.jwm_test_binary), "--private-profile", str(root)],
            env=env, check=True, timeout=75,
        )
    finally:
        remove_profile(root, runtime)

if __name__ == "__main__":
    main()
