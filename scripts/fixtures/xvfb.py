"""Start a private Xvfb using the caller's process tracking and cleanup."""
import os
import select
import time


def start_xvfb(spawn, width=1280, height=800):
    read_fd, write_fd = os.pipe()
    try:
        try:
            # A server reset after the last client disconnects would try to
            # announce the display again after the readiness pipe is closed.
            spawn("Xvfb", "-noreset", "-displayfd", str(write_fd), "-screen", "0",
                  f"{width}x{height}x24", "-nolisten", "tcp", pass_fds=(write_fd,))
        finally:
            os.close(write_fd)
        # The display digits and newline can arrive in separate writes.
        # Closing after just the digits can terminate Xvfb with EPIPE.
        deadline = time.monotonic() + 10
        report = bytearray()
        while not report.endswith(b"\n"):
            if not select.select([read_fd], [], [], max(0, deadline - time.monotonic()))[0]:
                raise TimeoutError("Xvfb readiness timeout")
            part = os.read(read_fd, 32)
            if not part or len(report) + len(part) > 32:
                raise RuntimeError("invalid Xvfb readiness report")
            report.extend(part)
        if not report[:-1].isdigit():
            raise RuntimeError(f"invalid Xvfb display number {report!r}")
        return ":" + report[:-1].decode("ascii")
    finally:
        os.close(read_fd)
