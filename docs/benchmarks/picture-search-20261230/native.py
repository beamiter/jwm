#!/usr/bin/python3
"""Optional production-path check just over the LRU limit, on private X11."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[3]
display = runpy.run_path(str(ROOT / "scripts/benchmark-picture-search-gtk.py"))["private_display"]
COUNT = 4224


def jpeg():
    exif = Image.Exif()
    exif[272] = "Fixture Cedar"
    data = io.BytesIO()
    Image.new("RGB", (24, 16), (20, 92, 215)).save(data, "JPEG", exif=exif)
    return data.getvalue()


def xdo(*args):
    return subprocess.run(["xdotool", *args], text=True, check=True, capture_output=True,
                          timeout=10).stdout.strip()


def wait(proc, probe, timeout=300):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if proc.poll() is not None:
            raise RuntimeError(f"viewer exited {proc.returncode}")
        if value := probe():
            return value
        time.sleep(.01)
    raise TimeoutError("timeout waiting for native Picture")


def complete(log, revision):
    for line in log.read_text().splitlines():
        if line.startswith(f"JWM_PHOTO_SEARCH revision={revision} "):
            numbers = {k: int(v) for k, v in re.findall(r"([a-z_]+)=(\d+)", line)}
            expected = COUNT if revision == 0 else 0
            if (numbers["scanned"], numbers["matches"], numbers["unavailable"]) != (COUNT, expected, 0):
                raise ValueError(line)
            return numbers
    return None


def exercise(proc, log, binary):
    def find_window():
        try:
            return xdo("search", "--onlyvisible", "--pid", str(proc.pid))
        except subprocess.CalledProcessError:
            return None

    window = wait(proc, find_window)
    if not window.isdecimal():
        raise ValueError("ambiguous window")
    xdo("windowfocus", "--sync", window)
    xdo("key", "ctrl+f")
    wait(proc, lambda: complete(log, 0))
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    query = "camera:absent"
    for suffix in [query, "x"]:
        if xdo("getwindowfocus") != window:
            raise ValueError("focus changed")
        revision = len(query) + int(suffix == "x")
        start = time.perf_counter_ns()
        xdo("type", "--clearmodifiers", "--delay", "1", suffix)
        trace = wait(proc, lambda: complete(log, revision))
        elapsed = time.perf_counter_ns() - start
        print(json.dumps(dict(binary_sha256=digest, query=query if suffix == query else query + suffix,
                              xdotool_to_observed_trace_ns=elapsed, trace=trace)), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        fixtures = root / "images"
        fixtures.mkdir()
        files = [fixtures / f"frame-{i:05}.jpg" for i in range(COUNT)]
        image = jpeg()
        for path in files:
            path.write_bytes(image)
        log = root / "viewer.log"
        with display("x11", root, True), log.open("w") as sink:
            env = dict(os.environ, HOME=tmp, XDG_CACHE_HOME=str(root / "cache"),
                       XDG_STATE_HOME=str(root / "state"), XDG_CONFIG_HOME=str(root / "config"),
                       XDG_DATA_HOME=str(root / "data"), JWM_PHOTO_SEARCH_TRACE="1")
            with subprocess.Popen([binary, "--", *files], env=env, stdout=sink,
                                  stderr=subprocess.STDOUT) as proc:
                try:
                    exercise(proc, log, binary)
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                    try:
                        proc.wait(5)
                    except subprocess.TimeoutExpired:
                        proc.kill()


if __name__ == "__main__":
    main()
