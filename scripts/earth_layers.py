"""Prepare the headless GL probes' texture unit 1 like celestial/earth_layers.rs."""

from PIL import Image

SIZE = (2048, 1024)
NIGHT_MAP = 'earth-nasa-night-2016.jpg'


def earth_layers(cloud_path, night_path):
    def layer(path):
        if path and path.is_file():
            with Image.open(path) as img:
                return img.convert('L').resize(SIZE, Image.Resampling.BILINEAR)
        return None

    clouds, night = layer(cloud_path), layer(night_path)
    zero = Image.new('L', SIZE)
    flag = Image.new('L', SIZE, 255 if clouds is not None else 0)
    return Image.merge('RGBA', (clouds or zero, night or zero, zero, flag))
