#!/usr/bin/env python3
"""Measure fresh-process first content pixels on an isolated Xvfb server.

Warm filesystem caches are the default. --cache-mode cold-owned uses only
private on-disk copies and requires zero-resident mincore proofs after per-file
POSIX_FADV_DONTNEED before every launch. It does not make libraries, compositor,
filesystem metadata or storage-device caches cold, and never drops global cache.
The result measures observed client pixels, not physical display presentation.
Requires built native applications, Xvfb, xdotool, ImageMagick and Pillow.
"""
import argparse
import contextlib
import ctypes
import mmap
import stat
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


class ColdProofError(RuntimeError):
    def __init__(self, message, evidence):
        super().__init__(message)
        self.evidence = evidence


def filesystem(path):
    """Linux statfs type, rejecting memory-backed cold storage explicitly."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.statfs.argtypes = [ctypes.c_char_p, ctypes.c_void_p]
    libc.statfs.restype = ctypes.c_int
    buffer = ctypes.create_string_buffer(256)
    if libc.statfs(os.fsencode(path), buffer):
        raise OSError(ctypes.get_errno(), "statfs failed")
    kind = ctypes.c_long.from_buffer(buffer).value & ((1 << (ctypes.sizeof(ctypes.c_long) * 8)) - 1)
    device = path.stat().st_dev
    return {"filesystem_type_hex": hex(kind), "device": device,
            "device_major": os.major(device), "device_minor": os.minor(device),
            "memory_backed": kind in (0x01021994, 0x858458f6)}


def residency(fd):
    """Inspect every file page without accessing mapped file bytes."""
    size = os.fstat(fd).st_size
    if size <= 0:
        raise ValueError("Cold residency requires a nonempty regular file")
    page_size = os.sysconf("SC_PAGE_SIZE")
    pages = (size + page_size - 1) // page_size
    vector = (ctypes.c_ubyte * pages)()
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
    libc.mincore.restype = ctypes.c_int
    # ACCESS_COPY provides a writable buffer address; no byte is read or written.
    # No MAP_POPULATE, MAP_LOCKED, readahead or private copy-on-write fault occurs.
    with mmap.mmap(fd, size, access=mmap.ACCESS_COPY) as mapping:
        address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
        if libc.mincore(address, size, vector):
            raise OSError(ctypes.get_errno(), "mincore failed")
    raw = bytes(vector)
    return {"bytes": size, "page_size": page_size, "page_count": pages,
            "resident_pages": sum(value & 1 for value in raw),
            "raw_vector_hex": raw.hex(), "resident_bit": 1,
            "monotonic_ns": time.monotonic_ns(), "unix_ns": time.time_ns()}


def file_identity(metadata):
    return {"device": metadata.st_dev, "inode": metadata.st_ino,
            "size": metadata.st_size, "mtime_ns": metadata.st_mtime_ns,
            "ctime_ns": metadata.st_ctime_ns}


@contextlib.contextmanager
def cold_owned(parent, executable, fixture, expected_executable, expected_fixture):
    evidence = {"method": "fsync + POSIX_FADV_DONTNEED + whole-file mincore",
                "verified_zero": False, "files": []}
    with tempfile.TemporaryDirectory(prefix="cold-sample-", dir=parent) as directory:
        root = Path(directory)
        descriptors = []
        try:
            evidence["storage"] = filesystem(root)
            if evidence["storage"]["memory_backed"]:
                raise ValueError("Cold-owned storage must be on disk, not tmpfs/ramfs")
            paths = []
            for role, source, expected in (("executable", executable, expected_executable),
                                           ("fixture", fixture, expected_fixture)):
                target = root / ("app" if role == "executable" else source.name)
                # Explicit userspace read/write avoids hard links and reflinks.
                with source.open("rb") as reader, target.open("xb") as writer:
                    shutil.copyfileobj(reader, writer, length=1024 * 1024)
                target.chmod(0o700 if role == "executable" else 0o600)
                fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW)
                descriptors.append(fd)
                metadata = os.fstat(fd)
                if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid() or metadata.st_nlink != 1:
                    raise ValueError("Cold copy is not an exclusively owned regular inode")
                if (metadata.st_dev, metadata.st_ino) == (source.stat().st_dev, source.stat().st_ino):
                    raise ValueError("Cold copy unexpectedly shares the source inode")
                copied_hash = sha256(target)
                if copied_hash != expected:
                    raise ValueError("Source bytes changed while making the cold copy")
                os.fsync(fd)
                entry = {"role": role, "owned_path": str(target), "sha256": copied_hash,
                         "identity": file_identity(metadata), "source_path": str(source),
                         "source_identity": file_identity(source.stat()), "before_advice": residency(fd)}
                evidence["files"].append(entry)
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                entry["after_advice"] = residency(fd)
                paths.append(target)
            # Probe both again after all preparation, immediately before launch.
            for fd, path, entry in zip(descriptors, paths, evidence["files"]):
                if file_identity(os.fstat(fd)) != entry["identity"] or file_identity(path.stat()) != entry["identity"]:
                    raise ValueError("Owned cold inode changed before launch")
                entry["prelaunch"] = residency(fd)
            if any(entry["prelaunch"]["resident_pages"] for entry in evidence["files"]):
                raise ValueError("Cold proof rejected: executable/fixture pages remain resident")
            evidence["verified_zero"] = True
            evidence["verified_monotonic_ns"] = time.monotonic_ns()
            yield paths[0], paths[1], evidence
        except ColdProofError:
            raise
        except Exception as error:
            evidence["error"] = str(error)
            raise ColdProofError(str(error), evidence) from error
        finally:
            for fd in descriptors:
                os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--source-root", type=Path, default=ROOT,
                        help="Git worktree used to build the binaries")
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument("--cache-mode", choices=("warm", "cold-owned"), default="warm")
    parser.add_argument("--cold-work-dir", type=Path,
                        help="On-disk parent for private per-sample copies; defaults to output-dir")
    parser.add_argument("--include-4k-jpeg", action="store_true",
                        help="Also measure a synthetic solid-color 3840x2160 JPEG fixture")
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
    if args.cache_mode == "cold-owned" and (not sys.platform.startswith("linux") or not hasattr(os, "posix_fadvise")):
        parser.error("cold-owned requires Linux mincore and POSIX_FADV_DONTNEED")
    from PIL import Image

    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    cold_parent = (args.cold_work_dir or output).resolve()
    if args.cache_mode == "cold-owned":
        cold_parent.mkdir(parents=True, exist_ok=True)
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
        "benchmark_tool": {"path": str(Path(__file__).resolve()), "sha256": sha256(Path(__file__))},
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
        "policy": {"cache": ("warm; fixture bytes read immediately before each launch; no cache dropping"
                              if args.cache_mode == "warm" else
                              "private executable and fixture copies: zero resident pages proven before each launch; no global cache dropping"),
                   "cache_mode": args.cache_mode,
                   "cold_failure_policy": "no launch without zero proof; rejected samples are excluded from quantiles and any cold warmup/sample failure fails the run",
                   "cold_scope": "only owned executable/fixture file pages; OS libraries, compositor, metadata and device caches can remain warm; no reboot claim",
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
        fixtures = [("jwm-image-viewer", "jwm-image-viewer", image,
                     {"format": "PNG", "width": 1920, "height": 1080, "kind": "synthetic solid RGB(240,20,20)"}),
                    ("jwm-notes", "jwm-notes", note, {"format": "UTF-8 Markdown", "kind": "synthetic block glyphs"})]
        if args.include_4k_jpeg:
            jpeg = work / "owned-4k.jpg"
            Image.new("RGB", (3840, 2160), (240, 20, 20)).save(jpeg, format="JPEG", quality=95)
            with Image.open(jpeg) as checked:
                assert checked.format == "JPEG" and checked.size == (3840, 2160)
            fixtures.append(("jwm-image-viewer-4k-jpeg", "jwm-image-viewer", jpeg,
                             {"format": "JPEG", "width": 3840, "height": 2160, "quality": 95,
                              "kind": "synthetic solid RGB(240,20,20); not representative photo entropy"}))
        with (output / "runtime.log").open("w") as log:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                                       "-screen", "0", "1280x900x24"], stdout=subprocess.PIPE, stderr=log)
            try:
                env["DISPLAY"] = ":" + server.stdout.readline().decode().strip()
                server.stdout.close()
                for case_name, name, fixture, fixture_metadata in fixtures:
                    case = {"name": case_name, "binary": name, "fixture": fixture_metadata, "fixture_sha256": sha256(fixture),
                            "fixture_bytes": fixture.stat().st_size, "samples": [], "warmup": []}
                    case["witness"] = (
                        "center 100x100 crop contains >9000 fixture-red pixels (R>220,G<50,B<50)"
                        if name == "jwm-image-viewer" else
                        "editor-only crop (50,180)-(600,430) contains >5000 bright block-glyph pixels; excludes chrome/caret")
                    for index in range(args.samples + args.warmup):
                        sample = {"index": index, "status": "failed", "launched": False}
                        process = None
                        started = None
                        preparation_started = time.monotonic_ns()
                        stack = contextlib.ExitStack()
                        try:
                            if args.cache_mode == "cold-owned":
                                executable, sample_fixture, proof = stack.enter_context(cold_owned(
                                    cold_parent, binaries / name, fixture,
                                    report["source"]["binary_sha256"][name], case["fixture_sha256"]))
                                sample["cold"] = proof
                            else:
                                fixture.read_bytes()
                                executable, sample_fixture = binaries / name, fixture
                            sample["preparation_ms"] = (time.monotonic_ns()-preparation_started)/1e6
                            started = time.monotonic_ns()
                            if args.cache_mode == "cold-owned":
                                sample["cold_proof_age_ms_at_launch_start"] = (started-proof["verified_monotonic_ns"])/1e6
                            process = subprocess.Popen([str(executable), "--", str(sample_fixture)],
                                                       env=env, stdout=log, stderr=log)
                            sample["launched"] = True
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
                                            pixels.save(output / f"{case_name}-last-content.png")
                                            break
                                except (subprocess.CalledProcessError, subprocess.TimeoutExpired, OSError) as error:
                                    last_error = str(error)
                                time.sleep(.005)
                            else:
                                raise RuntimeError(f"content witness timeout; last observer error={last_error}")
                        except Exception as error:
                            if isinstance(error, ColdProofError):
                                sample["cold"] = error.evidence
                                if not error.evidence["verified_zero"]:
                                    sample["status"] = "rejected-cold-proof"
                            if args.cache_mode == "cold-owned" and not sample["launched"] and not sample.get("cold", {}).get("verified_zero"):
                                sample["status"] = "rejected-cold-proof"
                                sample.setdefault("cold", {"verified_zero": False, "error": str(error)})
                            sample.update(error=str(error),
                                          elapsed_ms=(time.monotonic_ns()-started)/1e6 if started else None)
                        finally:
                            if process is not None:
                                process.terminate()
                                try:
                                    process.wait(timeout=3)
                                except subprocess.TimeoutExpired:
                                    process.kill()
                                    process.wait()
                            stack.close()
                        case["warmup" if index < args.warmup else "samples"].append(sample)
                    measured = case["samples"]
                    successful = [sample["elapsed_ms"] for sample in measured if sample["status"] == "passed"]
                    case.update(success_count=len(successful), failure_count=len(measured)-len(successful),
                                warmup_failure_count=sum(sample["status"] != "passed" for sample in case["warmup"]),
                                cold_proof_rejection_count=sum(sample["status"] == "rejected-cold-proof" for sample in case["warmup"] + measured),
                                **quantiles(successful))
                    report["cases"].append(case)
            finally:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()
    report["status"] = "passed" if all(not case["failure_count"] and
        (args.cache_mode != "cold-owned" or not case["warmup_failure_count"])
        for case in report["cases"]) else "failed"
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"status": report["status"], "report": str(output / "report.json"),
                      "report_sha256": sha256(output / "report.json"),
                      "cases": [{key: value for key, value in case.items()
                                 if key in ("name", "success_count", "failure_count", "p50_ms", "p95_ms", "p99_ms", "cold_proof_rejection_count")}
                                for case in report["cases"]]}, indent=2))
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
