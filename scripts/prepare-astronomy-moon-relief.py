#!/usr/bin/env python3
"""Derive the bundled lunar elevation field from NASA SVS CGI Moon Kit #4720.

Pass ldem_16_uint.tif from https://svs.gsfc.nasa.gov/4720/.
Requires NumPy and Pillow. No download occurs here or at runtime.
Pass --check to compare decoded grid values even when the local PNG
compressor differs from the one used for the release.
"""

import argparse
import hashlib
from pathlib import Path

import numpy as np
from PIL import Image

SOURCE_SHA256 = "45a2b32d56e81ed30db07fead8abc842b249b6511219d9ca2c53f81bc2dc5d62"
SIZE = (4096, 2048)


def area_sums(rows):
    """Integrate 45 input cells per 32 outputs in exact 1/32-cell units."""
    height, width = rows.shape
    cells, offset = divmod(np.arange(width * 32 // 45) * 45, 32)
    result = np.zeros((height, len(cells)), dtype=np.int32)
    # A footprint of 45/32 cells overlaps at most three source samples.
    # The last sample can extend past the array only with zero weight.
    for i in range(3):
        weight = np.minimum(45 + offset, 32 * (i + 1)) - np.maximum(offset, 32 * i)
        taps = np.minimum(cells + i, width - 1)
        result += rows[:, taps] * np.maximum(0, weight).astype(np.int32)
    return result


def elevations(path):
    if hashlib.sha256(path.read_bytes()).hexdigest() != SOURCE_SHA256:
        raise SystemExit("Unexpected source checksum. Use NASA's original ldem_16_uint.tif.")
    with Image.open(path) as source:
        if source.size != (5760, 2880) or source.tag_v2.get(258) != (16,):
            raise SystemExit("Expected the 16-pixels-per-degree unsigned LOLA TIFF.")
        levels = np.asarray(source, dtype=np.uint16)
    # Each source unit is half a meter. Keep the weighted sums unrounded
    # through both passes. Even 65535 * 45**2 fits in a signed 32-bit word.
    total = area_sums(area_sums(levels).T).T
    grid = 128 + (total - (20000 - 88) * 45**2) // (176 * 45**2)
    if grid.min() < 0 or grid.max() >= 255:
        raise SystemExit("Grid exceeds its storage range (255 means no elevation).")
    return grid.astype(np.uint8)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--output", type=Path, default=Path("assets/astronomy/moon-nasa-lola.png"))
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if not args.check and args.output.exists() and args.output.samefile(args.source):
        raise SystemExit("Choose an output path distinct from the original TIFF.")
    grid = elevations(args.source)
    if not args.check:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        Image.fromarray(grid).save(args.output, "PNG", compress_level=9)
    with Image.open(args.output) as stored:
        if stored.mode != "L" or stored.size != SIZE or not np.array_equal(stored, grid):
            raise SystemExit("Stored lunar elevations differ from the derived grid.")
    print(f"{args.output}  SHA256 {hashlib.sha256(args.output.read_bytes()).hexdigest()}")
    print(f"Grid  {grid.min()}..{grid.max()}  SHA256 {hashlib.sha256(grid.tobytes()).hexdigest()}")


if __name__ == "__main__":
    main()
