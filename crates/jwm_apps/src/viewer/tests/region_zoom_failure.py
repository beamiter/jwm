"""Bounded read-only evidence for a failed synthetic two-window zoom."""

import hashlib
import json
import subprocess
import time
from pathlib import Path

from region_viewport_pixels import HEADER, STATUS, color


def witness(env, args):
    """Do not send input or change X11 state while gathering evidence."""
    try:
        result = subprocess.run(
            args, env=env, capture_output=True, timeout=2, check=False,
        )
        return {
            "returncode": result.returncode,
            "stdout": result.stdout[:2048].decode(errors="replace"),
            "stderr": result.stderr[:512].decode(errors="replace"),
        }
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"error": type(error).__name__}


def archive_zoom_failure(directory, frame, captured_ns, reference, candidate,
                         primary_pid, primary_returncode, center, phase, env):
    """Archive the last *tested* candidate frame, not a later successful one.

    All witnesses are from the private fixture display. Queries happen only
    after the original deadline; their results cannot admit a passing test.
    """
    directory = Path(directory)
    report = {
        "phase": "candidate distinct 1:1 patch timeout",
        "deadline_observed_ns": time.monotonic_ns(),
        "last_tested_capture_ns": captured_ns,
        "primary_pid": primary_pid,
        "primary_returncode": primary_returncode,
        "reference_xid": reference,
        "candidate_xid": candidate,
        "expected_center": list(center),
        "expected_phase": phase,
        "last_tested_frame": None,
    }
    # Record the exact frame that failed the existing predicate, even if the
    # window disappears before the later focus/geometry probes.
    if frame is not None:
        path = directory / "candidate-zoom-last-tested.png"
        frame.save(path)
        evidence = {
            "width": frame.width, "height": frame.height,
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
        }
        if frame.mode == "RGB" and frame.width >= 48 and frame.height >= HEADER + STATUS + 48:
            x, y = frame.width // 2, HEADER + (frame.height - HEADER - STATUS) // 2
            for name, expected_phase in (("candidate", phase), ("reference", 0)):
                evidence[name + "_matching_patch_pixels"] = sum(
                    frame.getpixel((x + dx, y + dy)) ==
                    color(center[0] + dx, center[1] + dy, expected_phase)
                    for dy in range(-24, 24) for dx in range(-24, 24)
                )
        report["last_tested_frame"] = evidence
    # At most three bounded commands, each after the last tested frame.
    report["focus_after_timeout"] = witness(env, ["xdotool", "getwindowfocus"])
    for name, window in (("reference", reference), ("candidate", candidate)):
        report[name + "_geometry_after_timeout"] = witness(
            env, ["xdotool", "getwindowgeometry", "--shell", window]
        )
    (directory / "candidate-zoom-timeout.json").write_text(
        json.dumps(report, indent=2) + "\n"
    )
