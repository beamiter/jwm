import ctypes as C
import unittest

from region_x11_capture import ImageHeader, MASKS, pixels


class CapturePixels(unittest.TestCase):
    def image(self, order, width=2, height=2):
        raw = bytearray()
        for row in [[(1, 2, 3), (20, 80, 40)], [(2, 4, 6), (31, 41, 51)]]:
            for r, g, b in row:
                raw.extend([b, g, r, 254] if order == 0 else [254, r, g, b])
            raw.extend([98, 99, 100, 101])
        data = C.create_string_buffer(bytes(raw))
        header = ImageHeader()
        header.width, header.height = width, height
        header.format, header.depth, header.bits_per_pixel = 2, 24, 32
        header.data = C.addressof(data)
        header.red_mask, header.green_mask, header.blue_mask = MASKS
        header.byte_order, header.bytes_per_line = order, 12
        return header, data

    def test_native_truecolor_layouts_and_row_padding(self):
        for order in (0, 1):
            header, data = self.image(order)
            image = pixels(C.pointer(header), 2, 2)
            self.assertEqual(image.tobytes(), bytes([1, 2, 3, 20, 80, 40, 2, 4, 6, 31, 41, 51]))

    def test_wrong_geometry_short_stride_and_mask_fail_closed(self):
        header, data = self.image(0)
        with self.assertRaises(ValueError):
            pixels(C.pointer(header), 1, 2)
        header.bytes_per_line = 7
        with self.assertRaises(ValueError):
            pixels(C.pointer(header), 2, 2)
        header.bytes_per_line = 12
        header.red_mask = 0x0f0000
        with self.assertRaises(ValueError):
            pixels(C.pointer(header), 2, 2)

    def test_missing_data_is_not_read(self):
        header, data = self.image(1)
        header.data = None
        with self.assertRaises(ValueError):
            pixels(C.pointer(header), 2, 2)
