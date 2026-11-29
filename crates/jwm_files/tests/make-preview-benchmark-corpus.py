#!/usr/bin/env python3
"""Generate six synthetic files for a visible-content preview benchmark."""
import argparse
import hashlib
import json
import random
import zlib
from pathlib import Path

from PIL import Image, ImageDraw, __version__ as pillow_version, features

SPECS = (
    ("01-red.png", (480, 320), (228, 35, 39)),
    ("02-green.jpg", (640, 400), (28, 169, 66)),
    ("03-large-blue.jpg", (3200, 2400), (30, 68, 229)),
    ("04-yellow.png", (480, 320), (235, 201, 25)),
    ("05-magenta.jpg", (640, 400), (200, 42, 176)),
    ("06-cyan.png", (480, 320), (26, 190, 203)),
)
BYTE_LIMIT = 8 * 1024 * 1024
PIXEL_LIMIT = 8_388_608
AXIS_LIMIT = 8192


def fixture_image(index, size, rgb):
    width, height = size
    image = Image.new("RGB", size, (31, 31, 31))
    if size == (3200, 2400):
        texture = Image.frombytes(
            "RGB", (128, 128), random.Random(73731).randbytes(128 * 128 * 3)
        )
        for y in range(0, height, 128):
            for x in range(0, width, 128):
                image.paste(texture, (x, y))
    draw = ImageDraw.Draw(image)
    draw.rectangle((width // 8, height // 6, width * 7 // 8, height * 5 // 6), fill=rgb)
    # Keep the center marker solid for tolerant pixel sampling. Bars near the
    # lower edge are a second identifier for video and accessibility review.
    for bar in range(index):
        x = width // 5 + bar * (width // 10)
        draw.rectangle(
            (x, height * 2 // 3, x + width // 25, height * 3 // 4), fill="white"
        )
    return image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("new_directory", type=Path)
    root = parser.parse_args().new_directory
    root.mkdir(mode=0o700)
    images = root / "images"
    images.mkdir()
    entries = []
    for index, (name, size, rgb) in enumerate(SPECS, 1):
        path = images / name
        picture = fixture_image(index, size, rgb)
        if path.suffix == ".png":
            picture.save(path, compress_level=6)
        else:
            picture.save(path, quality=83, subsampling=2, progressive=False)
        body = path.read_bytes()
        if not (0 < len(body) <= BYTE_LIMIT and max(size) <= AXIS_LIMIT
                and 0 < size[0] * size[1] <= PIXEL_LIMIT):
            raise ValueError(f"outside JWM in-limit test envelope: {name}")
        with Image.open(path) as decoded:
            decoded.load()
            sampled = decoded.convert("RGB").getpixel((size[0] // 2, size[1] // 2))
        if max(abs(a - b) for a, b in zip(sampled, rgb)) > 8:
            raise ValueError(f"center marker changed during encoding: {name}")
        entries.append({
            "name": name,
            "size": list(size),
            "bytes": len(body),
            "sha256": hashlib.sha256(body).hexdigest(),
            "center_rgb": list(rgb),
            "bars": index,
        })
    record = {
        "schema": "jwm-preview-task-fixture-1",
        "root": "images",
        "pillow": pillow_version,
        "jpeg_codec": features.version_codec("jpg"),
        "zlib": zlib.ZLIB_RUNTIME_VERSION,
        "images": entries,
    }
    with (root / "manifest.json").open("x", encoding="utf-8", newline="\n") as handle:
        json.dump(record, handle, indent=2)
        handle.write("\n")


if __name__ == "__main__":
    main()
