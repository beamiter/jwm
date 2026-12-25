"""Generate an owned odd-sized RGB8 deflate tiled TIFF for region_bench."""
import struct
import sys
import zlib

import numpy as np

w, h, tile = 8003, 4001, 256
tiles = []
for ty in range((h + tile - 1) // tile):
    for tx in range((w + tile - 1) // tile):
        x = np.arange(tx * tile, (tx + 1) * tile, dtype=np.uint32)[None, :]
        y = np.arange(ty * tile, (ty + 1) * tile, dtype=np.uint32)[:, None]
        rgb = np.stack(((x * 31 + y * 7) % 256, (x * 11 + y * 13 + tx * 17) % 256, ((x ^ y) + ty * 29) % 256), axis=2).astype(np.uint8)
        tiles.append(zlib.compress(rgb.tobytes(), 1))
n = len(tiles)
fields = 12
bits = 8 + 2 + fields * 12 + 4
offsets = bits + 6
counts = offsets + n * 4
start = counts + n * 4
tags = [(256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, bits), (259, 3, 1, 8), (262, 3, 1, 2), (274, 3, 1, 1), (277, 3, 1, 3), (284, 3, 1, 1), (322, 4, 1, tile), (323, 4, 1, tile), (324, 4, n, offsets), (325, 4, n, counts)]
with open(sys.argv[1], "xb") as f:
    f.write(b"II" + struct.pack("<HIH", 42, 8, fields))
    for tag in tags:
        f.write(struct.pack("<HHII", *tag))
    f.write(struct.pack("<IHHH", 0, 8, 8, 8))
    for data in tiles:
        f.write(struct.pack("<I", start))
        start += len(data)
    for data in tiles:
        f.write(struct.pack("<I", len(data)))
    for data in tiles:
        f.write(data)
