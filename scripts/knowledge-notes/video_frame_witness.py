import os
import re
import subprocess
from io import BytesIO

from PIL import Image, ImageChops

MARKERS = ((0, 32, 24), (1, 264, 48), (2, 56, 112))
RADIUS = 2
HIGH = [int(v > 185) * 255 for v in range(256)]
LOW = [int(v < 65) * 255 for v in range(256)]


def frame_id(image, details=None):
    image = image.convert("RGB")

    def reject(reason):
        if details is not None:
            details["reason"] = reason
        return None

    if details is not None:
        details.update(width=image.width, height=image.height, anchors=[], votes=[])
    channels = image.split()
    high, low = ([ch.point(table) for ch in channels] for table in (HIGH, LOW))
    centers = []
    for index, x, y in MARKERS:
        other = [low[i] for i in range(3) if i != index]
        mask = ImageChops.multiply(ImageChops.multiply(high[index], other[0]), other[1])
        box = mask.getbbox()
        if box is None:
            if details is not None:
                details["missing_anchor"] = index
            return reject("anchor_missing")
        l, t, r, b = box
        w, h = r-l, b-t
        # Evaluate precisely the old predicate, using the same mask once.
        pixels = mask.crop(box).histogram()[255] if w >= 8 and h >= 8 else None
        if details is not None:
            details["anchors"].append({"index": index, "box": list(box), "pixels": pixels})
        if w < 8 or h < 8 or pixels < .7*w*h:
            return reject("anchor_shape")
        centers.append(((l+r)/2, (t+b)/2, w, h, x, y))
    red, green, blue = centers
    sx, sy = (green[0]-red[0])/232, (blue[1]-red[1])/88
    if min(sx, sy) < .5 or abs(sx-sy) > .025*max(sx, sy):
        return reject("geometry_scale")
    x0, y0 = red[0]-sx*32, red[1]-sy*24
    if x0 < -2 or y0 < -2 or x0+320*sx > image.width+2 or y0+180*sy > image.height+2:
        return reject("geometry_bounds")
    for cx, cy, w, h, x, y in centers:
        if (abs(cx-(x0+sx*x)) > 2 or abs(cy-(y0+sy*y)) > 2
                or abs(w-24*sx) > 2+.1*24*sx or abs(h-24*sy) > 2+.1*24*sy):
            return reject("geometry_anchor")
    bits = []
    for i in range(9):
        x, y = round(x0+sx*(105+14*i)), round(y0+sy*74)
        votes = [0, 0]
        for dy in (-RADIUS, 0, RADIUS):
            for dx in (-RADIUS, 0, RADIUS):
                r, g, b = image.getpixel((x+dx, y+dy))
                if b > 185 and r < 65 and g > 185:
                    votes[0] += 1
                if b > 185 and r > 185 and g < 65:
                    votes[1] += 1
        if details is not None:
            details["votes"].append(votes)
        if max(votes) < 8:
            return reject("bit_votes")
        bits.append(int(votes[1] > votes[0]))
    if sum(bits) % 2:
        return reject("parity")
    frame = sum(bit << index for index, bit in enumerate(bits[:7]))
    if frame >= 100:
        return reject("frame_range")
    if details is not None:
        details["reason"] = "recognized"
    return frame, bits[7]


def sample_window(window, details=None):
    # Keep this test scoped to the harness's isolated X11 window. No root capture.
    if not re.fullmatch(r"[0-9]+|0x[0-9a-fA-F]+", window):
        raise ValueError("expected an explicit X11 window ID")
    result = subprocess.run(
        ["import", "-window", window, "png:-"], capture_output=True,
        timeout=2, check=True,
    )
    with Image.open(BytesIO(result.stdout)) as image:
        observed = frame_id(image, details)
        # Retain only an already captured, bounded fixture image in memory.
        # The receipt checks ownership again before accepting it for failure evidence.
        if (details is not None and os.environ.get("JWM_EDITOR_PRIVATE_X11") == "1"
                and image.format == "PNG" and 0 < image.width <= 1280 and 0 < image.height <= 900
                and len(result.stdout) <= 2 * 1024 * 1024):
            details["_fixture_png"] = result.stdout
        return observed


def verify_fixture(path, source):
    """Check the actual encoded fixture before using its pixels as a witness."""
    import json
    from decimal import Decimal

    metadata = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_frames",
         "-show_entries", "frame=best_effort_timestamp_time,width,height",
         "-of", "json", str(path)],
        capture_output=True, timeout=10, check=True,
    )
    frames = json.loads(metadata.stdout)["frames"]
    if len(frames) != 100:
        raise ValueError("fixture does not contain exactly 100 video frames")
    for index, frame in enumerate(frames):
        if (frame["width"], frame["height"]) != (320, 180) or (
            Decimal(frame["best_effort_timestamp_time"]) != Decimal(index) / 25
        ):
            raise ValueError(f"fixture frame {index} has the wrong dimensions or timestamp")

    result = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", str(path),
         "-map", "0:v:0", "-frames:v", "101", "-f", "rawvideo",
         "-pix_fmt", "rgb24", "-"],
        capture_output=True, timeout=10, check=True,
    )
    frame_bytes = 320 * 180 * 3
    if len(result.stdout) != 100 * frame_bytes:
        raise ValueError("fixture does not contain exactly 100 marked 320x180 frames")
    for frame in range(100):
        pixels = result.stdout[frame * frame_bytes:(frame + 1) * frame_bytes]
        with Image.frombytes("RGB", (320, 180), pixels) as image:
            if frame_id(image) != (frame, source):
                raise ValueError(f"fixture frame {frame} has the wrong marker")
    print(f"Verified all 100 encoded frame markers for source {source}")


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=verify_fixture.__doc__)
    parser.add_argument("fixture")
    parser.add_argument("--source", type=int, choices=(0, 1), required=True)
    args = parser.parse_args()
    verify_fixture(args.fixture, args.source)
