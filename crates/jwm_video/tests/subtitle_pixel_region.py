"""Locate the screenshot's actual Video frame before testing subtitle pixels."""

import math

WIDTH, HEIGHT = 320, 180
# The three different colors and asymmetric positions identify scale, origin
# and orientation. Keep all three away from the cue at the bottom.
MARKERS = (("red", 32, 24), ("lime", 264, 48), ("blue", 56, 112))
PATCH = 24
CLOCK_X, CLOCK_Y = 156, 32
# Independent of the three geometry markers; the window can have the right
# geometry while still showing a frame from before the seek.
CLOCK = (
    ("cyan", "lt(t,1)", (False, True, True), "outside-seek"),
    ("magenta", "gte(t,1)*lt(t,1.8)", (True, False, True), "early"),
    ("cyan", "gte(t,1.8)*lt(t,2.2)", (False, True, True), "outside-seek"),
    ("yellow", "gte(t,2.2)*lt(t,2.6)", (True, True, False), "in-cue"),
    ("cyan", "gte(t,2.6)", (False, True, True), "outside-seek"),
)


def fixture_filter():
    source = f"color=c=black:size={WIDTH}x{HEIGHT}:rate=30"
    geometry = "".join(
        f",drawbox=x={x - PATCH // 2}:y={y - PATCH // 2}:w={PATCH}:h={PATCH}:c={color}:t=fill"
        for color, x, y in MARKERS
    )
    clock = "".join(
        f",drawbox=x={CLOCK_X - PATCH // 2}:y={CLOCK_Y - PATCH // 2}:w={PATCH}:h={PATCH}"
        f":c={color}:t=fill:enable='{enable}'"
        for color, enable, _, _ in CLOCK
    )
    return source + geometry + clock


def subtitle_pixels(image):
    width, height = image.get_width(), image.get_height()
    samples = image.get_pixels()
    stride, channels = image.get_rowstride(), image.get_n_channels()
    bounds = [[width, height, -1, -1, 0] for _ in MARKERS]
    for y in range(height):
        for x in range(width):
            index = y * stride + x * channels
            r, g, b = samples[index:index + 3]
            dominant = (r > 185 and max(g, b) < 65,
                        g > 185 and max(r, b) < 65,
                        b > 185 and max(r, g) < 65)
            for box, found in zip(bounds, dominant):
                if found:
                    box[0] = min(box[0], x)
                    box[1] = min(box[1], y)
                    box[2] = max(box[2], x)
                    box[3] = max(box[3], y)
                    box[4] += 1
    centers = []
    for (name, _, _), (left, top, right, bottom, count) in zip(MARKERS, bounds):
        w, h = right - left + 1, bottom - top + 1
        if w < 4 or h < 4 or count < .7 * w * h:
            raise ValueError(f"{name} video fiducial missing or ambiguous")
        centers.append(((left + right + 1) / 2, (top + bottom + 1) / 2, w, h))
    (r_x, r_y, _, _), (g_x, _, _, _), (_, b_y, _, _) = centers
    scale_x = (g_x - r_x) / (MARKERS[1][1] - MARKERS[0][1])
    scale_y = (b_y - r_y) / (MARKERS[2][2] - MARKERS[0][2])
    if min(scale_x, scale_y) <= 0 or abs(scale_x - scale_y) > .025 * max(scale_x, scale_y):
        raise ValueError("video fiducials do not have the fixture's aspect or orientation")
    x0, y0 = r_x - MARKERS[0][1] * scale_x, r_y - MARKERS[0][2] * scale_y
    for (name, x, y), (cx, cy, w, h) in zip(MARKERS, centers):
        if (abs(cx - (x0 + x * scale_x)) > 2 or abs(cy - (y0 + y * scale_y)) > 2
                or abs(w - PATCH * scale_x) > 2 + .1 * PATCH * scale_x
                or abs(h - PATCH * scale_y) > 2 + .1 * PATCH * scale_y):
            raise ValueError(f"{name} video fiducial inconsistent with fixture")
    right, bottom = x0 + WIDTH * scale_x, y0 + HEIGHT * scale_y
    if x0 < -2 or y0 < -2 or right > width + 2 or bottom > height + 2:
        raise ValueError("video fixture extends beyond the window screenshot")
    # Inset the edges to exclude UI chrome, but retain the full cue area.
    box = (max(0, math.ceil(x0 + 2)),
           max(0, math.ceil(y0 + 2)),
           min(width, math.floor(right - 2)),
           min(height, math.floor(bottom - 2)))
    count = 0
    for y in range(box[1], box[3]):
        for x in range(box[0], box[2]):
            index = y * stride + x * channels
            count += all(value > 160 for value in samples[index:index + 3])
    return count, box


def screenshot_clock(image, box):
    left, top, right, bottom = box
    x = round(left + (right - left) * CLOCK_X / WIDTH)
    y = round(top + (bottom - top) * CLOCK_Y / HEIGHT)
    stride, channels = image.get_rowstride(), image.get_n_channels()
    samples = image.get_pixels()
    bands = []
    for dy in (-2, 0, 2):
        for dx in (-2, 0, 2):
            start = (y + dy) * stride + (x + dx) * channels
            rgb = samples[start:start + 3]
            if len(rgb) != 3 or any(65 <= value <= 185 for value in rgb):
                bands.append(None)
                continue
            high = tuple(value > 185 for value in rgb)
            bands.append(next((band for _, _, code, band in CLOCK if high == code), None))
    return next((band for band in set(bands) if band and bands.count(band) >= 8), None)
