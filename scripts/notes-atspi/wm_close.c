/* Test-only, request normal WM close on the explicitly owned X11 fixture. */
#include <X11/Xlib.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    char *end;
    errno = 0;
    unsigned long id = strtoul(argv[1], &end, 10);
    if (errno || !id || *end) return 2;
    Display *display = XOpenDisplay(NULL);
    if (!display) return 3;
    Atom protocols = XInternAtom(display, "WM_PROTOCOLS", True);
    Atom close = XInternAtom(display, "WM_DELETE_WINDOW", True);
    Atom *supported = NULL;
    int count = 0, found = 0;
    if (protocols && close && XGetWMProtocols(display, id, &supported, &count)) {
        for (int i = 0; i < count; ++i) if (supported[i] == close) found = 1;
        XFree(supported);
    }
    if (!found) { XCloseDisplay(display); return 4; }
    XEvent event;
    memset(&event, 0, sizeof(event));
    event.xclient.type = ClientMessage;
    event.xclient.window = id;
    event.xclient.message_type = protocols;
    event.xclient.format = 32;
    event.xclient.data.l[0] = (long)close;
    event.xclient.data.l[1] = CurrentTime;
    int sent = XSendEvent(display, id, False, NoEventMask, &event);
    XSync(display, False);
    XCloseDisplay(display);
    return sent ? 0 : 5;
}
