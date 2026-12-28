// A steady X11 fixture for the virtual KMS guest. Crossing the input-only
// window swaps the cursor without touching a pixel of the red background.
#include <X11/Xlib.h>
#include <X11/cursorfont.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    Display *display = XOpenDisplay(NULL);
    if (!display) return 1;
    Window root = DefaultRootWindow(display);
    XDefineCursor(display, root, XCreateFontCursor(display, XC_crosshair));
    XSetWindowAttributes attrs = { .cursor = XCreateFontCursor(display, XC_left_ptr) };
    Window zone = XCreateWindow(display, root, 580, 200, 100, 100, 0, 0,
                                InputOnly, CopyFromParent, CWCursor, &attrs);
    XMapWindow(display, zone);
    XSync(display, False);
    puts("cursor windows ready");
    fflush(stdout);
    for (;;) pause();
}
