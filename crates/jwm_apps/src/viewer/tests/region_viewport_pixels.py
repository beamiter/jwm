"""One captured frame, one exact patch per visible source cell at unrotated 1:1."""

import hashlib


TILE = 512
HEADER = 108
STATUS = 32


def blue(x, y_block, phase=0):
    # Encode column block, row block and fixture identity independently.
    # Adding the block indices aliases diagonal translations of 251 pixels.
    return (x // 251, y_block, phase)[(x % 251) % 3] % 251


def color(x, y, phase=0):
    return (x % 251, y % 251, blue(x, y // 251, phase))


def patches(window, center, source=(16000, 12000)):
    """Return cell key and exact source/display center for each clipped patch.

    Deliberately limited to the runner's fixed, undecorated, integer 1x capture.
    Rotation/mirroring retain their independent center oracles.
    """
    width, height = window
    if width <= 0 or height <= HEADER + STATUS or width % 2 or height % 2:
        raise ValueError("expected even dimensions of the unrotated 1:1 frame")
    screen_x, screen_y = width // 2, (HEADER + height - STATUS) // 2
    left, top = center[0] - screen_x, center[1] + HEADER - screen_y
    right, bottom = left + width, top + height - STATUS - HEADER
    if not (0 <= left < right <= source[0] and 0 <= top < bottom <= source[1]):
        raise ValueError("visible source area falls outside the fixture")
    for ty in range(top // TILE, (bottom - 1) // TILE + 1):
        y0, y1 = max(top, ty*TILE), min(bottom, (ty+1)*TILE)
        for tx in range(left // TILE, (right - 1) // TILE + 1):
            x0, x1 = max(left, tx*TILE), min(right, (tx+1)*TILE)
            # 16x16 interior, or the full slice if a boundary exposes less.
            count_x, count_y = min(16, x1-x0), min(16, y1-y0)
            sx, sy = (x0+x1-count_x)//2, (y0+y1-count_y)//2
            yield ((tx, ty), (sx, sy), (sx-left, sy-top+HEADER), (count_x, count_y))


def inspect_frame(frame, center, phase=0):
    """Return (expected tile keys, mismatches) for one immutable capture."""
    keys, mismatches = [], []
    if frame.mode != "RGB":
        raise ValueError("expected RGB screenshot")
    for key, (sx, sy), (dx, dy), (w, h) in patches(frame.size, center):
        keys.append(key)
        actual = frame.crop((dx, dy, dx+w, dy+h)).tobytes()
        expected = bytes(ch for y in range(sy, sy+h) for x in range(sx, sx+w)
                         for ch in color(x, y, phase))
        if actual != expected:
            mismatches.append(key)
    return keys, mismatches

def archive_pan(frame, center, phase, path):
    """Persist the same frame that passed the pan oracle, not a fresh grab."""
    cells, missing = inspect_frame(frame, center, phase)
    assert len(cells) >= 4, "pan fixture no longer spans several tiles"
    if missing:
        return None
    frame.save(path)
    return {
        "cells": cells,
        "frame_size": frame.size,
        "source_center": center,
        "phase": phase,
        "png_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
    }


def full_pixel_oracle(window, center, phase=0):
    """Precompute exact visible pixels before the timed native 1:1 capture."""
    # Reuse geometry and source-bound checks, not the sparse sampling contract.
    list(patches(window, center))
    width, height = window
    left = center[0] - width // 2
    top = center[1] + HEADER - (HEADER + height - STATUS) // 2
    right = left + width
    bottom = top + height - HEADER - STATUS
    expected = bytes(c for y in range(top, bottom)
                     for x in range(left, right) for c in color(x, y, phase))
    crop = (0, HEADER, width, height - STATUS)

    def matches(frame):
        if frame.size != window or frame.mode != "RGB":
            raise ValueError("unexpected frame geometry or mode")
        return frame.crop(crop).tobytes() == expected

    return matches


def refusal_oracle(reference, center):
    """Match the complete no-image viewport against a same-build refusal.

    The central status text is anti-aliased and need not be achromatic.
    Reject a blank or image-filled reference and require zero surviving
    exact old-source samples in the 48x48 panned fixture patch.
    """
    from PIL import Image, ImageChops

    width, height = reference.size
    if reference.mode != "RGB" or width < 96 or height <= HEADER + STATUS + 64:
        raise ValueError("unexpected replacement reference geometry")
    viewport = (0, HEADER, width, height - STATUS)
    expected = reference.crop(viewport)
    background = Image.new("RGB", expected.size, expected.getpixel((0, 0)))
    message = ImageChops.difference(expected, background).getbbox()
    mid = expected.height // 2
    if message is None or not (
        0 < message[0] < width // 2 < message[2] < width
        and mid - 32 <= message[1] < message[3] <= mid + 32
    ):
        raise ValueError("reference must contain only a centered refusal message")
    x0, y0 = width // 2, HEADER + mid

    def inspect(frame):
        if frame.size != reference.size or frame.mode != "RGB":
            raise ValueError("unexpected refusal frame geometry or mode")
        actual = frame.crop(viewport)
        old = sum(
            frame.getpixel((x0 + dx, y0 + dy)) == color(center[0] + dx, center[1] + dy)
            for dy in range(-24, 24) for dx in range(-24, 24)
        )
        return actual.tobytes() == expected.tobytes() and old == 0, old

    return inspect
