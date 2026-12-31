"""GTK 4.6 X11 checks for Music controls missing the AT-SPI SHOWING state."""
import subprocess


def gtk46_target(node, pid, atspi, *, allow_popover=False):
    """Return the foreground Music window only for a mapped, owned control."""
    app = node.getApplication()
    if (app is None or app.get_process_id() != pid or app.get_toolkit_name() != "GTK"
            or not (app.get_toolkit_version() or "").startswith("4.6.")):
        return None
    bounds = node.queryComponent().getExtents(atspi.WINDOW_COORDS)
    if bounds.width <= 0 or bounds.height <= 0:
        return None
    popover = None
    for _ in range(14):
        state = node.getState()
        if not (state.contains(atspi.STATE_VISIBLE) and state.contains(atspi.STATE_SENSITIVE)):
            return None
        role = node.getRoleName()
        menu = allow_popover and role == "filler" and node.name == "GtkPopover"
        if role == "scroll pane" or menu or (role == "frame" and popover is None):
            area = node.queryComponent().getExtents(atspi.WINDOW_COORDS)
            if (bounds.x < area.x or bounds.y < area.y
                    or bounds.x + bounds.width > area.x + area.width
                    or bounds.y + bounds.height > area.y + area.height):
                return None
            if menu:
                if node.parent is None or node.parent.name != "GtkMenuButton":
                    return None
                popover = area
        if role == "frame":
            if (node.name != "JWM Music" or node.getApplication() != app
                    or not state.contains(atspi.STATE_ACTIVE) or not state.contains(atspi.STATE_SHOWING)):
                return None
            break
        node = node.parent
        if node is None:
            return None
    else:
        return None
    windows = subprocess.run(
        ["xdotool", "search", "--all", "--onlyvisible", "--pid", str(pid), "--name", "^JWM Music$"],
        timeout=3, capture_output=True, text=True, check=False,
    )
    focus = subprocess.run(["xdotool", "getwindowfocus", "-f"], timeout=3,
                           capture_output=True, text=True, check=False)
    window = focus.stdout.strip()
    if (windows.returncode or focus.returncode or not window.isdecimal()
            or windows.stdout.splitlines() != [window]):
        return None
    if popover is not None:
        # GTK reports bounds relative to the popover anchor before X11
        # repositions the popup. Require its own mapped, same-process surface.
        popup = subprocess.run(
            ["xdotool", "search", "--all", "--onlyvisible", "--pid", str(pid), "--name", "^jwm-music$"],
            timeout=3, capture_output=True, text=True, check=False,
        )
        # GTK tooltips can be separate, identically named X11 surfaces.
        # Accept exactly one popup with the accessible popover's dimensions.
        ids = popup.stdout.splitlines()
        if popup.returncode or not 1 <= len(ids) <= 8:
            return None
        matches = 0
        for xid in ids:
            if not xid.isdecimal() or xid == window:
                return None
            geometry = subprocess.run(["xdotool", "getwindowgeometry", "--shell", xid], timeout=3,
                                      capture_output=True, text=True, check=False)
            values = dict(line.split("=", 1) for line in geometry.stdout.splitlines() if "=" in line)
            if (not geometry.returncode and values.get("WIDTH") == str(popover.width)
                    and values.get("HEIGHT") == str(popover.height)):
                matches += 1
        if matches != 1:
            return None
    return window


def confirm_search_result(wait, title, pid, atspi):
    """Require one exact selected row and verify real focus movement on GTK 4.6."""
    def result(nodes):
        for listing in nodes:
            if (listing.getRoleName() != "list" or listing.name != "Library"
                    or listing.getApplication().get_process_id() != pid or listing.childCount != 1
                    or not listing.getState().contains(atspi.STATE_SENSITIVE)
                    or listing.getState().contains(atspi.STATE_BUSY)):
                continue
            row = listing[0]
            if row.childCount != 1 or not row.getState().contains(atspi.STATE_SELECTED):
                continue
            label = row[0]
            if label.getRoleName() != "label" or not label.name.startswith(title + "\n"):
                continue
            if label.getState().contains(atspi.STATE_SHOWING):
                return row, None
            window = gtk46_target(label, pid, atspi)
            if window and row.getState().contains(atspi.STATE_FOCUSABLE):
                return row, window
        return None

    row, window = wait(result)
    if window is None:
        return
    # Geometry alone cannot prove that the selected result is actionable.
    # Click once, then move keyboard focus away and back to the same live row.
    def focused(expected):
        wait(lambda nodes: result(nodes) == (row, window)
             and row.getState().contains(atspi.STATE_FOCUSED) == expected)

    rect = row[0].queryComponent().getExtents(atspi.WINDOW_COORDS)
    subprocess.run(["xdotool", "mousemove", "--window", window,
                    str(rect.x + rect.width // 2), str(rect.y + rect.height // 2), "click", "1"],
                   check=True, timeout=3)
    focused(True)
    for key, expected in (("shift+Tab", False), ("Tab", True)):
        subprocess.run(["xdotool", "key", "--clearmodifiers", key], check=True, timeout=3)
        focused(expected)
