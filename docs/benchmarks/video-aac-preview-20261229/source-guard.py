"""Check a local QuickTime reference never opens its distinct target."""
import ctypes
import json
import os
from pathlib import Path
import struct
import subprocess

root = Path(os.environ["VP"])
p = root / "controls" / "reference.mov"
target = root / "controls" / "indirect-target.mp4"
target.write_bytes((root / "fixtures" / "h264-short.mp4").read_bytes())

def atom(kind, body):
    return struct.pack(">I", len(body) + 8) + kind + body

destination = target.resolve().as_uri().encode() + b"\0"
redirect = b"\0" * 4 + b"url " + struct.pack(">I", len(destination)) + destination
p.write_bytes(atom(b"moov", atom(b"rmra", atom(b"rmda", atom(b"rdrf", redirect)))))

def stamp(path):
    s = path.stat()
    return struct.pack("<7Q", s.st_dev, s.st_ino, s.st_size,
                       s.st_mtime_ns // 10**9, s.st_mtime_ns % 10**9,
                       s.st_ctime_ns // 10**9, s.st_ctime_ns % 10**9).hex()

libc = ctypes.CDLL(None, use_errno=True)
fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
if fd < 0:
    raise OSError(ctypes.get_errno(), "private inotify init")
try:
    if libc.inotify_add_watch(fd, os.fsencode(target), 0x20) < 0:
        raise OSError(ctypes.get_errno(), "private target watch")

    def opens():
        try:
            return bool(os.read(fd, 65536))
        except BlockingIOError:
            return False

    # Positive control checks that an actual open of this distinct file is
    # observed by the original watcher before each negative trial.
    for name in ["baseline-worker", "narrow-worker"]:
        with target.open("rb") as file:
            assert file.read(1)
        assert opens(), "inotify positive control failed"
        with p.open("rb") as file:
            run = subprocess.run([str(root / name), "--thumbnail-worker", "0",
                                  stamp(p), str(p)], stdin=file,
                                 capture_output=True, timeout=2)
        observed = opens()
        source_error = b'src: Some("uridecodebin' in run.stderr and b'type: "error"' in run.stderr
        print(json.dumps(dict(variant=name, target_opened=observed,
                              decoder_error=source_error, exit_code=run.returncode,
                              stdout_bytes=len(run.stdout))), flush=True)
        assert not observed and source_error and run.returncode != 0 and not run.stdout
finally:
    os.close(fd)
