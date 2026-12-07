"""Strict receipts for a live Video capture, separate from seeded reopen."""
import os
from pathlib import Path
import re
import stat


def inspect_capture_launch(pid, parent_pid, binary, fixture, proc=Path("/proc")):
    """Require the owned Video process, original media and a private reply."""
    if min(pid, parent_pid) <= 0 or pid == parent_pid:
        raise ValueError("capture requires a fresh owned Video process")
    process = proc / str(pid)
    try:
        if (process / "exe").resolve(strict=True) != binary:
            raise ValueError("capture opened a different executable")
        status = (process / "status").read_text()
        parent = re.search(r"^PPid:\s*(\d+)$", status, re.MULTILINE)
        if not parent or int(parent[1]) != parent_pid:
            raise ValueError("capture was not launched by the selected Notes window")
        argv = (process / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        if (len(argv) != 7 or argv[1] != b"--knowledge-capture" or argv[5] != b"--" or
            argv[6] != os.fsencode(fixture["source"]) or
            not re.fullmatch(rb"[0-9a-f]{112}", argv[4]) or
            not all(re.fullmatch(rb"[0-9]{1,10}", fd) and int(fd) >= 3 for fd in argv[2:4]) or
            int(argv[2]) == int(argv[3])):
            raise ValueError("capture did not use two separate scoped descriptors")
        reply = (process / "fd" / os.fsdecode(argv[2])).stat()
        source = (process / "fd" / os.fsdecode(argv[3])).stat()
    except FileNotFoundError as error:
        raise ValueError("scoped capture process or descriptor vanished") from error
    if not stat.S_ISSOCK(reply.st_mode):
        raise ValueError("capture reply does not use a private socket")
    if not stat.S_ISREG(source.st_mode) or (source.st_dev, source.st_ino, source.st_size) != (
        fixture["source_device"], fixture["source_inode"], fixture["source_size"]
    ):
        raise ValueError("capture did not retain the selected source inode")
    return {"pid": pid, "parent_pid": parent_pid, "source_inode": source.st_ino}


def captured_note_uri(saved, original, at, seeded_uri):
    """The one source of truth is the exact saved draft bytes at the caret."""
    if not 0 <= at <= len(original):
        raise ValueError("invalid insertion offset")
    prefix, suffix = original[:at], original[at:]
    if not saved.startswith(prefix) or not saved.endswith(suffix) or len(saved) <= len(original):
        raise ValueError("capture changed existing note text or did not insert a citation")
    insertion = saved[at:len(saved)-len(suffix)]
    match = re.fullmatch(r"\[来源\]\((jwm-knowledge:excerpt/[0-9a-f]{32})\)".encode("utf-8"), insertion)
    if not match:
        raise ValueError("capture did not insert exactly one canonical citation")
    uri = match[1].decode("ascii")
    if uri == seeded_uri or saved.count(match[1]) != 1:
        raise ValueError("capture reused the seeded citation or inserted a duplicate")
    return uri
