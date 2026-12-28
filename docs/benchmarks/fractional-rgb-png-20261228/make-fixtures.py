#!/usr/bin/env python3
"""Generate the owned 4K RGB fixtures used by the paired CPU benchmark."""
import argparse
from pathlib import Path

import numpy as np
from PIL import Image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    root = parser.parse_args().root
    root.mkdir()
    w, h = 3840, 2160
    y, x = np.indices((h, w), dtype=np.uint32)
    for name in ("bars", "texture"):
        if name == "bars":
            channels = (
                x // 128 * 71 + y // 180 * 19,
                x // 256 * 31 + y // 120 * 53,
                x // 64 * 17 + y // 240 * 127,
            )
        else:
            channels = (
                x * 31 + y * 17 + (x * y >> 10),
                x * 11 + y * 97 + (x * y >> 9),
                x * 71 + y * 13 + (x * y >> 11),
            )
        pixels = np.stack([c % 256 for c in channels], axis=-1).astype(np.uint8)
        path = root / f"rgb-{name}.png"
        Image.fromarray(pixels, "RGB").save(path, compress_level=6)
        if path.stat().st_size > 8 * 1024 * 1024:
            raise ValueError("PNG exceeds the production source-byte limit")


if __name__ == "__main__":
    main()
