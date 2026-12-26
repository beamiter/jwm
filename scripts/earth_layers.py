"""Prepare the headless GL probes' texture unit 1 like astronomy_wallpaper.rs::decode_earth_layers."""

from PIL import Image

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
    flag = Image.new('L', SIZE, 255 if clouds is not None else 0)
    inverse = (night or zero).point(lambda value: 255 - value)
    return Image.merge('RGBA', (clouds or zero, flag, zero, inverse))
