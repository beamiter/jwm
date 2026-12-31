"""Private Xvfb sessions using the caller's process tracking and cleanup."""
import os
import select
import time


def desktop_environment(work, *, file_logs=False):
    """Isolate the nested desktop before starting its X server and bus."""
    from private_x11_glx import FIXTURE

    # Use the same login-session filtering as the private GLX and Eva tests.
    # Xvfb alone does not detach a process from the login user's input seat.
    env = FIXTURE.isolated_environment()
    for key, name in (("HOME", "home"), ("XDG_CONFIG_HOME", "config"),
                      ("XDG_CACHE_HOME", "cache"), ("XDG_DATA_HOME", "data"),
                      ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "runtime"),
                      ("XDG_PICTURES_DIR", "pictures")):
        path = work / name
        path.mkdir(mode=0o700)
        env[key] = str(path)
    if file_logs:
        # Frame-feedback tests pin the current JWM's open files to retain
        # evidence even when the process exits or rotates its log.
        log_dir = work.resolve() / "logs"
        log_dir.mkdir(mode=0o700)
        env["JWM_LOG_DIR"] = str(log_dir)
    return env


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
