"""Validate GTK 4.6's timeline controls on the private Video display."""
import subprocess


def _x11(*args):
    result = subprocess.run(["xdotool", *args], timeout=3, capture_output=True, text=True)
    return result.stdout.splitlines() if result.returncode == 0 else []


def _inside(node, area):
    return (node.width > 0 and node.height > 0 and node.x >= area.x and node.y >= area.y
            and node.x + node.width <= area.x + area.width
            and node.y + node.height <= area.y + area.height)


def timeline_showing(node, slider, pid, window, atspi):
    """Require a mapped owned timeline. Callers also check real input and pixels."""
    if node.getState().contains(atspi.STATE_SHOWING):
        return True
    # GTK 4.6 omits SHOWING on both a mapped range and its preview label.
    app = node.getApplication()
    if (app is None or app.get_process_id() != pid or app.get_toolkit_name() != "GTK"
            or not (app.get_toolkit_version() or "").startswith("4.6.")
            or slider.getRoleName() != "slider" or slider.name != "Playback position"
            or not slider.getState().contains(atspi.STATE_FOCUSABLE)):
        return False
    preview = node != slider
    if preview and (node.getRoleName() != "label" or not node.name.startswith("Preview 00:")):
        return False
    caption = node.queryComponent().getExtents(atspi.WINDOW_COORDS) if preview else None
    area = slider.queryComponent().getExtents(atspi.WINDOW_COORDS)
    popup = None
    for _ in range(12):
        if node is None or node.getApplication() != app:
            return False
        state = node.getState()
        if not (state.contains(atspi.STATE_VISIBLE) and state.contains(atspi.STATE_SENSITIVE)):
            return False
        if preview and node.parent == slider:
            if node.getRoleName() != "filler" or node.name != "GtkPopover":
                return False
            popup = node.queryComponent().getExtents(atspi.WINDOW_COORDS)
            if not _inside(caption, popup):
                return False
        if node.getRoleName() == "frame":
            if (node.name != "JWM Video" or not state.contains(atspi.STATE_ACTIVE)
                    or not state.contains(atspi.STATE_SHOWING)
                    or not _inside(area, node.queryComponent().getExtents(atspi.WINDOW_COORDS))):
                return False
            break
        node = node.parent
    else:
        return False
    if preview and popup is None:
        return False
    owned = ["search", "--all", "--onlyvisible", "--pid", str(pid), "--name"]
    if _x11(*owned, "^JWM Video$") != [window] or _x11("getwindowfocus", "-f") != [window]:
        return False
    if not preview:
        return True
    # GTK gives bounds relative to the slider before X11 positions the
    # popup. Match its mapped size, excluding unrelated tooltip windows.
    ids = _x11(*owned, "^jwm-video$")
    if not 1 <= len(ids) <= 8:
        return False
    matches = 0
    for xid in ids:
        if not xid.isdecimal() or xid == window:
            return False
        geometry = _x11("getwindowgeometry", "--shell", xid)
        if f"WIDTH={popup.width}" in geometry and f"HEIGHT={popup.height}" in geometry:
            matches += 1
    return matches == 1
