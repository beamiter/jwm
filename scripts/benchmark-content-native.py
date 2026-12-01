#!/usr/bin/env python3
"""Measure fresh-process first content pixels on an isolated Xvfb server.

Warm filesystem caches, software X11 capture and observer overhead are included.
The result measures observed client pixels, not physical display presentation.
Requires built native applications, Xvfb, xdotool, ImageMagick and Pillow.
"""
import argparse
import hashlib
import io
import json
import math
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def run(argv, env=None, timeout=10):
    return subprocess.check_output(list(map(str, argv)), env=env, stderr=subprocess.PIPE,
                                   timeout=timeout)


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def quantiles(values):
    ordered = sorted(values)
    return {f"p{percentile}_ms": ordered[max(0, math.ceil(len(ordered) * percentile / 100) - 1)]
            for percentile in (50, 95, 99)} if ordered else {}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--source-root", type=Path, default=ROOT,
                        help="Git worktree used to build the binaries")
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.samples < 1 or args.warmup < 0 or args.timeout <= 0:
        parser.error("samples must be positive, warmup nonnegative and timeout positive")
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "import"):
        if not shutil.which(tool):
            parser.error(f"Required tool unavailable: {tool}")
    if not args.under_bus:
        return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                *sys.argv[1:], "--under-bus"])
    from PIL import Image

    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    binaries = args.bin_dir.resolve()
    for name in ("jwm-notes", "jwm-image-viewer"):
        if not (binaries / name).is_file():
            parser.error(f"Missing binary: {binaries / name}")
    source_root = args.source_root.resolve()
    commit = run(["git", "-C", source_root, "rev-parse", "HEAD"]).decode().strip()
    diff = run(["git", "-C", source_root, "diff", "HEAD", "--binary"])
    status = run(["git", "-C", source_root, "status", "--porcelain=v1"]).decode()
    untracked = run(["git", "-C", source_root, "ls-files", "--others", "--exclude-standard", "-z"])
    untracked_hashes = {os.fsdecode(path): sha256(source_root / os.fsdecode(path))
                        for path in untracked.split(b"\0") if path and (source_root / os.fsdecode(path)).is_file()}
    (output / "source.diff").write_bytes(diff)
    report = {
        "schema_version": 1,
        "metric": "process launch to first captured content pixels",
        "source": {"commit": commit, "status": status, "diff_sha256": hashlib.sha256(diff).hexdigest(),
                   "untracked_sha256": untracked_hashes,
                   "binary_sha256": {name: sha256(binaries / name) for name in ("jwm-notes", "jwm-image-viewer")},
                   "binary_directory": str(binaries),
                   "build_source_association": "current source snapshot and binary hashes recorded separately; build provenance requires matching build log"},
        "environment": {"platform": platform.platform(), "machine": platform.machine(),
                        "cpu_count": os.cpu_count(), "cpuinfo": Path("/proc/cpuinfo").read_text(),
                        "meminfo": Path("/proc/meminfo").read_text(),
                        "display": "private Xvfb 1280x900x24, software client capture",
                        "python": platform.python_version(),
                        "tool_sha256": {tool: sha256(Path(shutil.which(tool)))
                                        for tool in ("Xvfb", "xdotool", "import")}},
        "policy": {"cache": "warm; fixture bytes read immediately before each launch; no cache dropping",
                   "process": "fresh process per sample, one owned D-Bus session and Xvfb per run",
                   "warmup_per_case": args.warmup, "samples_per_case": args.samples,
                   "poll_sleep_ms": 5, "timeout_seconds": args.timeout,
                   "percentiles": "nearest rank over successful measured samples",
                   "timing": "includes subprocess launch, window discovery and screenshot polling overhead",
                   "presentation": "client pixel observation only"},
        "cases": [],
    }
    with tempfile.TemporaryDirectory(prefix="jwm-content-benchmark-") as temporary:
        work = Path(temporary)
        runtime = work / "runtime"
        runtime.mkdir(mode=0o700)
        env = dict(os.environ, HOME=str(work), XDG_RUNTIME_DIR=str(runtime),
                   XDG_DATA_HOME=str(work / "data"), XDG_CONFIG_HOME=str(work / "config"),
                   XDG_CACHE_HOME=str(work / "cache"), GIO_USE_VFS="local")
        for variable in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET"):
            env.pop(variable, None)
        image = work / "owned-image.png"
        Image.new("RGB", (1920, 1080), (240, 20, 20)).save(image)
        note = work / "owned-note.md"
        note.write_text(("█" * 32 + "\n") * 16, encoding="utf8")
        with (output / "runtime.log").open("w") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                                       "-screen", "0", "1280x900x24"], stdout=subprocess.PIPE, stderr=log)
            try:
                env["DISPLAY"] = ":" + server.stdout.readline().decode().strip()
                server.stdout.close()
                for name, fixture in (("jwm-image-viewer", image), ("jwm-notes", note)):
                    case = {"name": name, "fixture_sha256": sha256(fixture),
                            "fixture_bytes": fixture.stat().st_size, "samples": [], "warmup": []}
                    case["witness"] = (
                        "center 100x100 crop contains >9000 fixture-red pixels (R>220,G<50,B<50)"
                        if name == "jwm-image-viewer" else
                        "editor-only crop (50,180)-(600,430) contains >5000 bright block-glyph pixels; excludes chrome/caret")
                    for index in range(args.samples + args.warmup):
                        fixture.read_bytes()
                        started = time.monotonic_ns()
                        process = subprocess.Popen([str(binaries / name), "--", str(fixture)],
                                                   env=env, stdout=log, stderr=log)
                        sample = {"index": index, "status": "failed"}
                        try:
                            deadline = time.monotonic() + args.timeout
                            last_error = None
                            while time.monotonic() < deadline:
                                if process.poll() is not None:
                                    raise RuntimeError(f"process exited {process.returncode} before content")
                                try:
                                    windows = run(["xdotool", "search", "--onlyvisible", "--class",
                                                   "org.jwm"], env).splitlines()
                                    if windows:
                                        pixels = Image.open(io.BytesIO(run(["import", "-window", windows[-1].decode(), "png:-"], env))).convert("RGB")
                                        if name == "jwm-image-viewer":
                                            x, y = pixels.width // 2, pixels.height // 2
                                            count = sum(r > 220 and g < 50 and b < 50
                                                        for r, g, b in pixels.crop((x-50, y-50, x+50, y+50)).getdata())
                                            painted = count > 9000
                                        else:
                                            count = sum(min(color) > 180 for color in pixels.crop((50, 180, 600, 430)).getdata())
                                            painted = count > 5000
                                        if painted:
                                            sample.update(status="passed", elapsed_ms=(time.monotonic_ns()-started)/1e6,
                                                          witness_pixel_count=count)
                                            pixels.save(output / f"{name}-last-content.png")
                                            break
                                except (subprocess.CalledProcessError, subprocess.TimeoutExpired, OSError) as error:
                                    last_error = str(error)
                                time.sleep(.005)
                            else:
                                raise RuntimeError(f"content witness timeout; last observer error={last_error}")
                        except Exception as error:
                            sample.update(error=str(error), elapsed_ms=(time.monotonic_ns()-started)/1e6)
                        finally:
                            process.terminate()
                            try:
                                process.wait(timeout=3)
                            except subprocess.TimeoutExpired:
                                process.kill()
                                process.wait()
                        case["warmup" if index < args.warmup else "samples"].append(sample)
                    measured = case["samples"]
                    successful = [sample["elapsed_ms"] for sample in measured if sample["status"] == "passed"]
                    case.update(success_count=len(successful), failure_count=len(measured)-len(successful),
                                **quantiles(successful))
                    report["cases"].append(case)
            finally:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()
    report["status"] = "passed" if all(not case["failure_count"] for case in report["cases"]) else "failed"
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"status": report["status"], "report": str(output / "report.json"),
                      "cases": [{key: value for key, value in case.items()
                                 if key in ("name", "success_count", "failure_count", "p50_ms", "p95_ms", "p99_ms")}
                                for case in report["cases"]]}, indent=2))
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
