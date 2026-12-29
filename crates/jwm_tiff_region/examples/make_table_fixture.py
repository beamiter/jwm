"""Owned classic TIFF with many ordinary LONG tile table entries."""
import argparse
import struct
import zlib
from pathlib import Path

import numpy as np


def make(path, w, h, tile, endian, compressed):
    assert 1 < ((w + tile - 1) // tile) * ((h + tile - 1) // tile) <= 65536
    pack = lambda fmt, *v: struct.pack(endian + fmt, *v)
    n = ((w + tile - 1) // tile) * ((h + tile - 1) // tile)
    fields = 12
    bits = 8 + 2 + fields * 12 + 4
    offsets = bits + 6
    counts = offsets + n * 4
    start = counts + n * 4
    tags = [(256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, bits),
            (259, 3, 1, 8 if compressed else 1), (262, 3, 1, 2),
            (274, 3, 1, 1), (277, 3, 1, 3), (284, 3, 1, 1),
            (322, 4, 1, tile), (323, 4, 1, tile),
            (324, 4, n, offsets), (325, 4, n, counts)]
    with path.open("xb") as f:
        f.write((b"II" if endian == "<" else b"MM") + pack("HIH", 42, 8, fields))
        for tag, kind, count, value in tags:
            f.write(pack("HHI", tag, kind, count))
            f.write(pack("HH", value, 0) if kind == 3 and count == 1 else pack("I", value))
        f.write(pack("IHHH", 0, 8, 8, 8))
        f.write(bytes(n * 8))
        entries = []
        for ty in range((h + tile - 1) // tile):
            for tx in range((w + tile - 1) // tile):
                x = np.arange(tx * tile, (tx + 1) * tile, dtype=np.uint32)[None, :]
                y = np.arange(ty * tile, (ty + 1) * tile, dtype=np.uint32)[:, None]
                rgb = np.stack(((x * 31 + y * 7) % 256,
                                (x * 11 + y * 13) % 256,
                                (x ^ y) % 256), axis=2).astype(np.uint8).tobytes()
                data = zlib.compress(rgb, 1) if compressed else rgb
                entries.append((f.tell(), len(data)))
                f.write(data)
        assert entries[0][0] == start
        f.seek(offsets)
        for offset, _ in entries:
            f.write(pack("I", offset))
        for _, size in entries:
            f.write(pack("I", size))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("path", type=Path)
    p.add_argument("width", type=int)
    p.add_argument("height", type=int)
    p.add_argument("tile", type=int)
    p.add_argument("--big", action="store_true")
    p.add_argument("--deflate", action="store_true")
    a = p.parse_args()
    make(a.path, a.width, a.height, a.tile, ">" if a.big else "<", a.deflate)
