"""Read-only evidence for the private Picture citation and oriented pixels."""
from io import BytesIO
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import struct
import subprocess


def source_version(path):
    info = Path(path).stat()
    words = (info.st_dev, info.st_ino, info.st_size,
             *divmod(info.st_mtime_ns, 10**9), *divmod(info.st_ctime_ns, 10**9))
    return struct.pack("<7Q", *(word % (1 << 64) for word in words)).hex()


def inspect_picture_launch(pid, parent_pid, binary, fixture, proc=Path("/proc")):
    if min(pid, parent_pid) <= 0 or pid == parent_pid:
        raise ValueError("capture requires a fresh owned Picture process")
    process = proc / str(pid)
    try:
        if (process / "exe").resolve(strict=True) != binary:
            raise ValueError("wrong Picture executable")
        parent = re.search(r"^PPid:\s*(\d+)$", (process / "status").read_text(), re.MULTILINE)
        if not parent or int(parent[1]) != parent_pid:
            raise ValueError("Picture was not started by the selected Notes process")
        argv = (process / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
        expected = fixture["source_version"]
        if (len(argv) != 6 or argv[1] != b"--knowledge-capture" or argv[4] != b"--"
                or argv[5] != os.fsencode(fixture["path"])
                or not re.fullmatch(rb"[0-9]{1,10}", argv[2]) or int(argv[2]) < 3
                or not re.fullmatch(r"[0-9a-f]{112}", expected) or argv[3] != expected.encode()):
            raise ValueError("invalid private Picture launch")
        reply = (process / "fd" / os.fsdecode(argv[2])).stat()
        if not stat.S_ISSOCK(reply.st_mode) or source_version(fixture["path"]) != expected:
            raise ValueError("private reply or source version mismatch")
    except FileNotFoundError as error:
        raise ValueError("private Picture process or descriptor vanished") from error
    return {"pid": pid, "parent_pid": parent_pid, "source_version": expected}


def picture_rows(database):
    with sqlite3.connect(Path(database).as_uri() + "?mode=ro", uri=True) as db:
        return {row[0]: (row[1], row[2], row[3], json.loads(row[4])) for row in db.execute(
            "SELECT e.id,v.document_id,v.captured_path,v.fingerprint,e.anchor_json "
            "FROM excerpts e JOIN versions v ON v.id=e.version_id WHERE e.anchor_kind='image-region'")}


def verify_picture_row(rows, previous, uri, fixture):
    identity = uri.rsplit("/", 1)[1]
    if set(rows) != set(previous) | {identity} or identity in previous or any(
        rows[key] != value for key, value in previous.items()
    ):
        raise ValueError("expected precisely one fresh Picture record")
    document, path, fingerprint, anchor = rows[identity]
    if (document != fixture["document"] or path != os.fsencode(fixture["path"])
            or len(fingerprint) != 88 or fingerprint[:56].hex() != fixture["source_version"]
            or anchor != {"version":1,"frame":fixture["frame"],"selection":{"region":fixture["region"]}}):
        raise ValueError("stored Picture source, frame or selected region differs")
    return anchor


def quadrant_witness(image):
    """Recognize the four EXIF-oriented color quadrants, not merely one color.

    A bright central selection or tinted rectangle may hide some pixels; use
    the medians of pure pixels per color. The minimum span prevents icons or
    a generic colored status from passing as the source image.
    """
    image = image.convert("RGB")
    points = {key: [] for key in ("blue", "red", "yellow", "green")}
    for y in range(0, image.height, 2):
        for x in range(0, image.width, 2):
            r, g, b = image.getpixel((x, y))
            key = ("blue" if b > 190 and r < 65 and g < 65 else
                   "red" if r > 190 and g < 65 and b < 65 else
                   "yellow" if r > 190 and g > 190 and b < 65 else
                   "green" if g > 190 and r < 65 and b < 65 else None)
            if key:
                points[key].append((x, y))
    centers = {}
    for key, coords in points.items():
        if len(coords) < 12:
            return None
        xx, yy = zip(*coords)
        centers[key] = (sorted(xx)[len(xx)//2], sorted(yy)[len(yy)//2])
    blue, red, yellow, green = (centers[key] for key in points)
    dx = min(red[0], green[0]) - max(blue[0], yellow[0])
    dy = min(yellow[1], green[1]) - max(blue[1], red[1])
    if (dx < 4 or dy < 4 or
            max(abs(blue[0]-yellow[0]), abs(red[0]-green[0])) > max(4, dx/3)
            or max(abs(blue[1]-red[1]), abs(yellow[1]-green[1])) > max(4, dy/3)):
        return None
    return {"centers": centers, "samples": {key: len(coords) for key, coords in points.items()}}


def sample_picture(window, bounds=None):
    if not re.fullmatch(r"[0-9]+|0x[0-9a-fA-F]+", window):
        raise ValueError("expected exact private X11 window")
    from PIL import Image
    result = subprocess.run(["import", "-window", window, "png:-"], capture_output=True,
                            timeout=2, check=True)
    with Image.open(BytesIO(result.stdout)) as image:
        if bounds is not None:
            left, top, right, bottom = bounds
            if not (0 <= left < right <= image.width and 0 <= top < bottom <= image.height):
                return None
            image = image.crop(bounds)
        else:
            image = image.crop((image.width // 5, image.height // 4,
                                image.width * 4 // 5, image.height * 3 // 4))
        return quadrant_witness(image)


def video_caret_left_count(saved, uri):
    """Move from EOF into the exact earlier canonical URI, not by visual rows."""
    link = ("[来源](" + uri + ")").encode()
    if saved.count(link) != 1:
        raise ValueError("ambiguous saved Video link")
    # Place the caret one character before the closing parenthesis.
    at = saved.index(link) + len(link) - 2
    tail = saved[at:].decode("utf-8")
    # By construction the test appends only LF and canonical link characters;
    # reject any other input rather than counting Unicode graphemes incorrectly.
    if not all(c.isascii() or c in "来源" for c in tail):
        raise ValueError("unexpected suffix in fixture")
    return len(tail)
