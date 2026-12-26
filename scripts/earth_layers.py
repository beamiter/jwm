"""Prepare the headless GL probes' texture unit 1 like astronomy_wallpaper.rs::decode_earth_layers."""

from PIL import Image, ImageChops

SIZE = (2048, 1024)
NIGHT_MAP = 'earth-nasa-night.jpg'


def earth_layers(cloud_path, night_path):
    def layer(path, channel):
        if path and path.is_file():
            with Image.open(path) as img:
                return img.convert(channel).resize(SIZE, Image.Resampling.LANCZOS).getchannel(0)
        return None

    clouds, night = layer(cloud_path, 'RGB'), layer(night_path, 'L')
    zero = Image.new('L', SIZE)
    inverse = (night or zero).point(lambda value: 255 - value)
    if clouds is None:
        return Image.merge('RGBA', (zero, zero, zero, inverse))
    return cloud_slopes(clouds, inverse)


def cloud_slopes(clouds, inverse):
    """Match Rust's signed central differences, including its rounding."""
    def slope(a, b):
        pos = ImageChops.subtract(a, b, scale=2)
        neg = ImageChops.subtract(b, a, scale=2)
        return ImageChops.subtract(pos, neg, offset=128)

    east = slope(ImageChops.offset(clouds, -1, 0), ImageChops.offset(clouds, 1, 0))
    below = ImageChops.offset(clouds, 0, -1)
    above = ImageChops.offset(clouds, 0, 1)
    w, h = clouds.size
    below.paste(clouds.crop((0, h-1, w, h)), (0, h-1))
    above.paste(clouds.crop((0, 0, w, 1)), (0, 0))
    return Image.merge('RGBA', (clouds, east, slope(below, above), inverse))
