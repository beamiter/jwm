"""Button activation for Music's isolated GTK/X11 smoke drivers."""

import subprocess

import pyatspi
from gi.repository import GLib
from gtk_music_visibility import gtk46_target


BUTTON_ROLES = ("push button", "toggle button", "radio button", "check box", "menu button")


def _showing_button(node, pid):
    if node.getRoleName() not in BUTTON_ROLES:
        return False
    state = node.getState()
    return state.contains(pyatspi.STATE_SHOWING) or (
        state.contains(pyatspi.STATE_FOCUSABLE)
        and gtk46_target(node, pid, pyatspi, allow_popover=True) is not None
    )


def _children(node):
    return (node[index] for index in range(node.childCount))


def _invoke(node):
    try:
        action = node.queryAction()
        return action.nActions > 0 and action.doAction(0)
    except (GLib.Error, NotImplementedError):
        return False


def activate_button(name, nodes, wait, pid):
    node = wait(
        lambda: next((node for node in nodes() if node.name == name and _showing_button(node, pid)), None)
    )
    if _invoke(node):
        return
    # GTK can expose the GtkMenuButton wrapper and its actionable toggle separately.
    for child in _children(node):
        if _showing_button(child, pid) and _invoke(child):
            return

    if not node.getState().contains(pyatspi.STATE_SHOWING):
        raise AssertionError(f"{name} must acknowledge a real AT-SPI button action on GTK 4.6")
    bounds = node.queryComponent().getExtents(pyatspi.WINDOW_COORDS)
    assert bounds.x >= 0 and bounds.y >= 0 and bounds.width > 0 and bounds.height > 0, (name, bounds)
    window = subprocess.check_output(
        ["xdotool", "search", "--onlyvisible", "--all", "--pid", str(pid), "--name", "^JWM Music$"],
        text=True,
    ).splitlines()[0]
    subprocess.run(
        ["xdotool", "windowfocus", "--sync", window, "mousemove", "--window", window,
         str(bounds.x + bounds.width // 2), str(bounds.y + bounds.height // 2), "click", "1"],
        check=True,
    )


def slider_labeled(sliders, name):
    # GTK need not expose the tooltip as the Scale's accessible description.
    for slider in sliders:
        if any(node.getRoleName() == "label" and node.name == name for node in _children(slider.parent)):
            return slider
    return None
