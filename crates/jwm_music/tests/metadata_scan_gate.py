"""Finite fixture gate for exactly one production pinned-file ffprobe.

Only the new fixture's actual metadata request can publish the ready marker.
The ordinary preflight goes directly to real ffprobe, and unexpected metadata
requests fail. The gate never fabricates metadata and retains the product's
3-second deadline by holding for at most 2.5 seconds.
"""
import time

PROBE_ARGUMENTS = [
    "-v", "error", "-protocol_whitelist", "file",
    "-show_entries", "format=duration:format_tags=title,artist,album:stream=codec_type",
    "-of", "json", "/proc/self/fd/0",
]


def install_metadata_gate(shim, *, count_preflights=False):
    source = """#!/usr/bin/python3
import os
from pathlib import Path
import sys
import time
"""
    source += "expected = " + repr(PROBE_ARGUMENTS) + "\n"
    source += "count_preflights = " + repr(count_preflights) + "\n"
    source += """real = os.environ["JWM_TEST_REAL_PROBE"]
if sys.argv[1:] == ["-version"]:
    if count_preflights:
        with Path(os.environ["JWM_TEST_PREFLIGHT_LOG"]).open("a") as receipt:
            receipt.write(f"{os.getpid()} {time.monotonic_ns()}\\n")
    os.execv(real, [real, *sys.argv[1:]])
target = Path(os.environ["JWM_TEST_METADATA_TARGET"])
if sys.argv[1:] != expected or not os.path.samestat(target.stat(), os.fstat(0)):
    raise SystemExit("unexpected metadata fixture or arguments")
entered = Path(os.environ["JWM_TEST_PROBE_READY"])
release = Path(os.environ["JWM_TEST_PROBE_RELEASE"])
if entered.exists() or release.exists():
    raise SystemExit("metadata gate already used")
started = time.monotonic_ns()
marker = entered.with_suffix(".tmp")
with marker.open("x") as f:
    f.write(f"{os.getpid()} {started}")
marker.replace(entered)
while not release.exists():
    if time.monotonic_ns() - started >= 2_500_000_000:
        raise SystemExit("metadata test gate expired")
    time.sleep(.01)
if time.monotonic_ns() - started >= 2_500_000_000:
    raise SystemExit("metadata test gate expired")
os.execv(real, [real, *sys.argv[1:]])
"""
    shim.write_text(source)
    shim.chmod(0o700)


def read_metadata_gate(marker):
    pid, started = map(int, marker.read_text().split())
    if pid <= 0 or not 0 <= time.monotonic_ns() - started < 2_500_000_000:
        raise ValueError("stale or invalid metadata gate")
    return pid, started

def install_parallel_metadata_gate(shim):
    """Exactly two distinct owned metadata inputs, independent one-use markers.

    Keep the production deadline and real fd/argv checks. A shared release
    permits both original probes to exec real ffprobe, never fake metadata.
    """
    source = """#!/usr/bin/python3
import os
from pathlib import Path
import sys
import time
"""
    source += "expected = " + repr(PROBE_ARGUMENTS) + "\n"
    source += r"""real = os.environ["JWM_TEST_REAL_PROBE"]
if sys.argv[1:] == ["-version"]:
    with Path(os.environ["JWM_TEST_PREFLIGHT_LOG"]).open("a") as receipt:
        receipt.write(f"{os.getpid()} {time.monotonic_ns()}\n")
    os.execv(real, [real, *sys.argv[1:]])
targets = [Path(os.environ["JWM_TEST_METADATA_TARGET"]),
           Path(os.environ["JWM_TEST_METADATA_SECOND_TARGET"])]
matches = [i for i, target in enumerate(targets)
           if os.path.samestat(target.stat(), os.fstat(0))]
if sys.argv[1:] != expected or len(matches) != 1:
    raise SystemExit("unexpected parallel metadata fixture or arguments")
entered = Path(os.environ["JWM_TEST_PROBE_READY"] + f"-{matches[0]}")
release = Path(os.environ["JWM_TEST_PROBE_RELEASE"])
if entered.exists() or release.exists():
    raise SystemExit("parallel metadata gate already used")
started = time.monotonic_ns()
marker = entered.with_suffix(f".{os.getpid()}.tmp")
with marker.open("x") as f:
    f.write(f"{os.getpid()} {started}")
try:
    os.link(marker, entered)
finally:
    marker.unlink()
while not release.exists():
    if time.monotonic_ns() - started >= 2_500_000_000:
        raise SystemExit("parallel metadata test gate expired")
    time.sleep(.01)
if time.monotonic_ns() - started >= 2_500_000_000:
    raise SystemExit("parallel metadata test gate expired")
os.execv(real, [real, *sys.argv[1:]])
"""
    shim.write_text(source)
    shim.chmod(0o700)
