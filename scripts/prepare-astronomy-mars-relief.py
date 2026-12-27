#!/usr/bin/env python3
"""Build a registered Mars height field from NASA PDS MOLA MEGDR topography.

Supply the original megt90n000eb.img (see assets/astronomy/README.md).
Requires NumPy and Pillow. Use --check to compare decoded cells independently
of the PNG compressor. Neither the conversion nor JWM needs network access.
"""

import argparse
import hashlib
from pathlib import Path

import numpy as np
from PIL import Image

SOURCE_SHA256 = "d18d9b9ab8c5516d02e157dd2cde0f1d0d160c21940e953ba22391269a545e7b"
SIZE = (5760, 2880)


def elevations(path):
    raw = path.read_bytes()
    if hashlib.sha256(raw).hexdigest() != SOURCE_SHA256:
        raise SystemExit("Unexpected source checksum. Use the original megt90n000eb.img.")
    # Signed metres above the areoid, north first, longitude 0..360 east.
    # Centre the prime meridian to match Viking. Round to the nearest
    # height code, retaining every sample. Differences drive the shader.
    metres = np.frombuffer(raw, dtype=">i2").reshape(SIZE[::-1])
    grid = 72 + (metres + 60) // 120
    if grid.min() < 0 or grid.max() >= 255:
        raise SystemExit("Elevation exceeds the 120 m/code storage range.")
    return np.roll(grid.astype(np.uint8), SIZE[0] // 2, axis=1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--output", type=Path, default=Path("assets/astronomy/mars-nasa-mola.png"))
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if not args.check and args.output.exists() and args.output.samefile(args.source):
        raise SystemExit("Choose an output path distinct from the original IMG.")
    grid = elevations(args.source)
    if not args.check:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        Image.fromarray(grid).save(args.output, "PNG", compress_level=9)
    with Image.open(args.output) as stored:
        if stored.mode != "L" or stored.size != SIZE or not np.array_equal(stored, grid):
            raise SystemExit("Stored Mars elevations differ from the derived grid.")
    print(f"{args.output}  SHA256 {hashlib.sha256(args.output.read_bytes()).hexdigest()}")
    print(f"Grid  {grid.min()}..{grid.max()}  SHA256 {hashlib.sha256(grid.tobytes()).hexdigest()}")


if __name__ == "__main__":
    main()
