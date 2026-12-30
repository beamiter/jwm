"""Asymmetric JPEG EXIF fixtures and a pixel witness for native Picture tests."""
import io
import struct

SIZE = (261, 161)
COLORS = ((235, 20, 35), (30, 225, 45), (25, 40, 230), (235, 215, 25))
# Independent EXIF quadrant oracle in screen order TL, TR, BL, BR.
ORDER = {1: (0, 1, 2, 3), 2: (1, 0, 3, 2), 3: (3, 2, 1, 0),
         4: (2, 3, 0, 1), 6: (2, 0, 3, 1)}
TOLERANCE = 8


def write_fixtures(directory):
    """Encode once; only the orientation field of the APP1 segment varies."""
    from PIL import Image

    directory.mkdir()
    image = Image.new("RGB", SIZE)
    w, h = SIZE
    for color, box in zip(COLORS, ((0, 0, w // 2, h // 2),
                                  (w // 2, 0, w, h // 2),
                                  (0, h // 2, w // 2, h),
                                  (w // 2, h // 2, w, h))):
        image.paste(color, box)
    stream = io.BytesIO()
    image.save(stream, format="JPEG", quality=95, subsampling=0)
    encoded = stream.getvalue()
    assert encoded.startswith(b"\xff\xd8")
    paths = {}
    for orientation in ORDER:
        exif = Image.Exif()
        exif[274] = orientation
        payload = exif.tobytes()
        segment = b"\xff\xe1" + struct.pack(">H", len(payload) + 2) + payload
        path = directory / f"quadrants-exif-{orientation}.jpg"
        path.write_bytes(encoded[:2] + segment + encoded[2:])
        paths[orientation] = path
    return paths


def matches(frame, orientation, *, actual_size):
    """Require one oriented image extent and four correct interior patches."""
    from PIL import Image, ImageChops

    frame = frame.convert("RGB")
    channels = frame.split()
    union = Image.new("L", frame.size)
    for color in COLORS:
        masks = [channel.point([255 if abs(value - sample) <= TOLERANCE else 0
                                for value in range(256)])
                 for channel, sample in zip(channels, color)]
        union = ImageChops.lighter(union, ImageChops.multiply(
            masks[0], ImageChops.multiply(masks[1], masks[2])))
    box = union.getbbox()
    if box is None:
        return False
    left, top, right, bottom = box
    w, h = right - left, bottom - top
    expected = SIZE[::-1] if orientation == 6 else SIZE
    if actual_size and (w, h) != expected:
        return False
    if not actual_size and abs(w * expected[1] - h * expected[0]) > 2 * sum(expected):
        return False
    if min(w, h) < 40:
        return False
    for (x, y), index in zip(((left + w // 4, top + h // 4),
                               (left + 3 * w // 4, top + h // 4),
                               (left + w // 4, top + 3 * h // 4),
                               (left + 3 * w // 4, top + 3 * h // 4)),
                              ORDER[orientation]):
        patch = frame.crop((x - 4, y - 4, x + 5, y + 5))
        if any(max(abs(a - b) for a, b in zip(pixel, COLORS[index])) > TOLERANCE
               for pixel in patch.getdata()):
            return False
    return True
