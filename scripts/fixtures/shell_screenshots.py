"""Screenshot metadata and pixel access for shared shell acceptance runs."""


def screenshot_path(destination, root):
    """Keep in-tree reports portable and resolved external paths usable."""
    return str(destination.relative_to(root) if destination.is_relative_to(root) else destination)


def pixel_data(image):
    """Pillow 12.1 introduced get_flattened_data and deprecated getdata."""
    if hasattr(image, "get_flattened_data"):
        return image.get_flattened_data()
    return image.getdata()


def activity_center(before, after):
    """Locate the capsule that changed in the fixture's 42 px high header."""
    from itertools import groupby
    from PIL import ImageChops

    # A time, CPU readout or graph can change in the same frame. Require
    # a continuous change in the button fill across the body of the bar.
    assert before.size == after.size
    band = (0, 13, before.width, 39)
    diff = ImageChops.difference(before.crop(band).convert("RGB"), after.crop(band).convert("RGB"))
    counts = [0] * diff.width
    for index, rgb in enumerate(pixel_data(diff)):
        if max(rgb) >= 16:
            counts[index % diff.width] += 1
    runs = (list(xs) for changed, xs in groupby(range(diff.width), lambda x: counts[x] >= 12)
            if changed)
    # A workspace button can also change its fill. It is only 32 px wide.
    candidates = [xs for xs in runs if 34 <= len(xs) <= 290]
    if len(candidates) == 1:
        return candidates[0][len(candidates[0]) // 2], 26
    return None


def wait_for_header_change(before, capture, wait_for, label):
    """Use the painted bounds as the click target, including off-center activities."""
    from PIL import Image

    with Image.open(before) as baseline:
        def changed():
            with Image.open(capture(label)) as current:
                return activity_center(baseline, current)

        return wait_for(changed, f"header paints {label}")
