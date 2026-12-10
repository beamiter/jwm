"""In-process RGB capture for the fixture's private 24-bit Xvfb."""
import ctypes as C
import time

from PIL import Image

# Public XImage prefix through blue_mask. Read only validated 24-bit TrueColor.
class ImageHeader(C.Structure):
    _fields_ = [
        ("width", C.c_int), ("height", C.c_int), ("xoffset", C.c_int),
        ("format", C.c_int), ("data", C.c_void_p),
        ("byte_order", C.c_int), ("bitmap_unit", C.c_int),
        ("bitmap_bit_order", C.c_int), ("bitmap_pad", C.c_int),
        ("depth", C.c_int), ("bytes_per_line", C.c_int), ("bits_per_pixel", C.c_int),
        ("red_mask", C.c_ulong), ("green_mask", C.c_ulong), ("blue_mask", C.c_ulong),
    ]



def bind_xlib():
    x = C.CDLL("libX11.so.6")
    header = C.POINTER(ImageHeader)
    P, L, U, I = C.c_void_p, C.c_ulong, C.c_uint, C.c_int
    for name, result, arguments in [
        ("XOpenDisplay", P, [C.c_char_p]), ("XCloseDisplay", I, [P]),
        ("XDefaultScreen", I, [P]), ("XDefaultRootWindow", L, [P]),
        ("XDisplayWidth", I, [P, I]), ("XDisplayHeight", I, [P, I]),
        ("XGetImage", header, [P, L, I, I, U, U, L, I]),
        ("XDestroyImage", I, [header]),
    ]:
        func = getattr(x, name)
        func.restype, func.argtypes = result, arguments
    return x



MASKS = (0xff0000, 0x00ff00, 0x0000ff)


def pixels(image, width, height):
    hdr = image.contents
    masks = (hdr.red_mask, hdr.green_mask, hdr.blue_mask)
    if not (width > 0 and height > 0 and width * height <= 1_000_000 and
            (hdr.width, hdr.height) == (width, height) and
            hdr.format == 2 and hdr.depth == 24 and hdr.xoffset == 0 and
            hdr.bits_per_pixel == 32 and hdr.byte_order in (0, 1) and
            masks == MASKS and hdr.data and
            4 * width <= hdr.bytes_per_line <= 4 * width + 64):
        raise ValueError("unexpected Xvfb pixel format or dimensions")
    data = C.string_at(hdr.data, hdr.bytes_per_line * height)
    mode = "BGRX" if hdr.byte_order == 0 else "XRGB"
    return Image.frombytes("RGB", (width, height), data, "raw", mode,
                           hdr.bytes_per_line, 1)


class X11Capture:
    def __init__(self, display):
        if not display.startswith(":") or not display[1:].isdigit():
            raise ValueError("expected the fixture's private display")
        self.lib = bind_xlib()
        self.dpy = self.lib.XOpenDisplay(display.encode("ascii"))
        if not self.dpy:
            raise RuntimeError("private Xvfb unavailable")
        self.root = self.lib.XDefaultRootWindow(self.dpy)
        screen = self.lib.XDefaultScreen(self.dpy)
        self.size = (self.lib.XDisplayWidth(self.dpy, screen),
                     self.lib.XDisplayHeight(self.dpy, screen))

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.lib.XCloseDisplay(self.dpy)
        self.dpy = None

    def frame(self, rectangle):
        x, y, width, height = rectangle
        if not (0 <= x < x + width <= self.size[0] and
                0 <= y < y + height <= self.size[1] and width * height <= 1_000_000):
            raise ValueError("capture window off-screen or exceeds the bounded area")
        start = time.monotonic_ns()
        image = self.lib.XGetImage(self.dpy, self.root, x, y, width, height,
                                   C.c_ulong(-1).value, 2)
        end = time.monotonic_ns()
        if not image:
            raise RuntimeError("Xvfb returned no image")
        try:
            return pixels(image, width, height), start, end
        finally:
            self.lib.XDestroyImage(image)
