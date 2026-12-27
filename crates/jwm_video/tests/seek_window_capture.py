"""Bounded persistent XGetImage capture of one verified fixture window.

The byte decoder follows scripts/test-terminal-exit-x11.py. No root capture,
desktop enumeration, input, or writes. The caller brackets every sample with
the original window/PID/service/track ownership checks.
"""
import ctypes as C
import ctypes.util
import re

class XImage(C.Structure):
    _fields_ = [("width", C.c_int), ("height", C.c_int), ("xoffset", C.c_int),
                ("format", C.c_int), ("data", C.c_void_p), ("byte_order", C.c_int),
                ("bitmap_unit", C.c_int), ("bitmap_bit_order", C.c_int), ("bitmap_pad", C.c_int),
                ("depth", C.c_int), ("bytes_per_line", C.c_int), ("bits_per_pixel", C.c_int),
                ("red_mask", C.c_ulong), ("green_mask", C.c_ulong), ("blue_mask", C.c_ulong),
                ("obdata", C.c_void_p), ("functions", C.c_void_p * 6)]


def ximage_format(metadata):
    """Accept explicit byte-aligned truecolor formats; reject unknown layouts."""
    width, height = metadata["width"], metadata["height"]
    bpp, stride = metadata["bits_per_pixel"], metadata["bytes_per_line"]
    order, pad = metadata["byte_order"], metadata["bitmap_pad"]
    if not (0 < width <= 1280 and 0 < height <= 900):
        raise ValueError("invalid XImage dimensions")
    if metadata["format"] != 2 or metadata["xoffset"] != 0:
        raise ValueError("XImage must be unshifted ZPixmap")
    if bpp not in (24, 32) or metadata["depth"] not in (24, 32) or metadata["depth"] > bpp:
        raise ValueError("unsupported XImage depth/bits_per_pixel")
    if order not in (0, 1) or metadata["bitmap_bit_order"] not in (0, 1):
        raise ValueError("unknown XImage byte/bitmap order")
    if pad not in (8, 16, 32) or metadata["bitmap_unit"] not in (8, 16, 32):
        raise ValueError("unsupported XImage bitmap unit/pad")
    minimum = width * (bpp // 8)
    expected_stride = (minimum + pad // 8 - 1) // (pad // 8) * (pad // 8)
    if stride != expected_stride or stride * height > 1280 * 900 * 4:
        raise ValueError("invalid XImage row stride/buffer size")
    layout = ["X"] * (bpp // 8)
    for channel, mask in (("R", metadata["red_mask"]), ("G", metadata["green_mask"]), ("B", metadata["blue_mask"])):
        shifts = [shift for shift in range(0, bpp, 8) if mask == 0xff << shift]
        if len(shifts) != 1:
            raise ValueError("unsupported XImage channel mask")
        position = shifts[0] // 8 if order == 0 else bpp // 8 - 1 - shifts[0] // 8
        if layout[position] != "X":
            raise ValueError("overlapping XImage channel masks")
        layout[position] = channel
    rawmode = "".join(layout)
    if rawmode not in ("RGB", "BGR", "RGBX", "BGRX", "XRGB", "XBGR"):
        raise ValueError("unsupported Pillow raw XImage channel ordering: " + rawmode)
    return rawmode, stride * height


def decode_ximage(data, metadata):
    from PIL import Image
    rawmode, size = ximage_format(metadata)
    if len(data) != size:
        raise ValueError("XImage buffer length does not match stride * height")
    return Image.frombytes("RGB", (metadata["width"], metadata["height"]), data,
                           "raw", rawmode, metadata["bytes_per_line"], 1)



class WindowCapture:
    """Read only the supplied private X11 client, with a persistent connection."""

    def __init__(self, display_name, window):
        if not re.fullmatch(r"[0-9]+|0x[0-9a-fA-F]+", window):
            raise ValueError("expected an explicit fixture window")
        self.window = int(window, 16 if window.startswith("0x") else 10)
        if self.window <= 0:
            raise ValueError("invalid fixture window")
        self.lib = C.CDLL(C.util.find_library("X11"))
        ptr, win = C.c_void_p, C.c_ulong
        signatures = {
            "XOpenDisplay": ([C.c_char_p], ptr),
            "XGetGeometry": ([ptr, win, C.POINTER(win), C.POINTER(C.c_int), C.POINTER(C.c_int),
                              C.POINTER(C.c_uint), C.POINTER(C.c_uint), C.POINTER(C.c_uint), C.POINTER(C.c_uint)], C.c_int),
            "XGetImage": ([ptr, win, C.c_int, C.c_int, C.c_uint, C.c_uint, win, C.c_int], C.POINTER(XImage)),
            "XDestroyImage": ([C.POINTER(XImage)], C.c_int),
            "XCloseDisplay": ([ptr], C.c_int),
        }
        for name, (args, result) in signatures.items():
            function = getattr(self.lib, name)
            function.argtypes, function.restype = args, result
        self.display = self.lib.XOpenDisplay(display_name.encode())
        if not self.display:
            raise RuntimeError("cannot open private X11 display")

    def grab(self):
        if not self.display:
            raise RuntimeError("fixture capture already closed")
        root, x, y = C.c_ulong(), C.c_int(), C.c_int()
        width, height, border, depth = (C.c_uint() for _ in range(4))
        if not self.lib.XGetGeometry(self.display, self.window, C.byref(root), C.byref(x), C.byref(y),
                                    C.byref(width), C.byref(height), C.byref(border), C.byref(depth)):
            raise RuntimeError("cannot query fixture window geometry")
        if root.value == self.window or not (0 < width.value <= 1280 and 0 < height.value <= 900):
            raise ValueError("refusing root or out-of-bounds fixture capture")
        image = self.lib.XGetImage(self.display, self.window, 0, 0, width.value, height.value, C.c_ulong(-1), 2)
        if not image:
            raise RuntimeError("fixture window XGetImage failed")
        try:
            metadata = {name: getattr(image.contents, name) for name, _ in XImage._fields_
                        if name not in ("data", "obdata", "functions")}
            _, size = ximage_format(metadata)
            if (metadata["width"], metadata["height"]) != (width.value, height.value) or not image.contents.data:
                raise ValueError("XImage geometry/data mismatch")
            return decode_ximage(C.string_at(image.contents.data, size), metadata)
        finally:
            self.lib.XDestroyImage(image)

    def close(self):
        if self.display:
            self.lib.XCloseDisplay(self.display)
            self.display = None
