from pathlib import Path
import numpy as np
from PIL import Image

root = Path(__file__).resolve().parent / 'fixtures'
root.mkdir(exist_ok=True)
x = np.arange(3840, dtype=np.uint32)[None, :]
y = np.arange(2160, dtype=np.uint32)[:, None]
v = (x // 7) * 13 + (y // 11) * 27 + (x % 5) * 3
for mode, count in [('L', 1), ('LA', 2), ('RGB', 3), ('RGBA', 4)]:
    samples = np.stack([(v + c * 71).astype(np.uint8) for c in range(count)], axis=-1)
    if count == 1:
        samples = samples[:, :, 0]
    Image.fromarray(samples).save(root / (mode + '.png'), compress_level=1)
