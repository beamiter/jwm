"""Deliver a fixture path through GTK's native X11 paste binding."""
from contextlib import contextmanager
import subprocess
import tempfile


def focused_location(node, atspi, dialog):
    """Callers also verify the owning process and named chooser ancestor."""
    state = node.getState()
    if not (state.contains(atspi.STATE_FOCUSED) and state.contains(atspi.STATE_EDITABLE)):
        return False
    if state.contains(atspi.STATE_SHOWING):
        return True
    # GTK 4.6.9 exposes FOCUSED, EDITABLE, VISIBLE and SENSITIVE on its
    # mapped location entry, but omits SHOWING. Only accept that exact GTK
    # control on 4.6 with the private chooser owning X11 keyboard focus.
    if not (state.contains(atspi.STATE_VISIBLE) and state.contains(atspi.STATE_SENSITIVE)
            and node.name == "GtkFileChooserEntry" and node.getRole() == atspi.ROLE_TEXT):
        return False
    app = node.getApplication()
    if (app is None or app.get_toolkit_name() != "GTK"
            or not (app.get_toolkit_version() or "").startswith("4.6.")):
        return False
    bounds = node.queryComponent().getExtents(atspi.WINDOW_COORDS)
    if bounds.width <= 0 or bounds.height <= 0:
        return False
    focus = subprocess.run(
        ["xdotool", "getwindowfocus", "-f"], capture_output=True, text=True,
        timeout=3, check=False,
    )
    return focus.returncode == 0 and focus.stdout.strip() == dialog


@contextmanager
def clipboard(payload):
    with tempfile.TemporaryFile() as source:
        source.write(payload)
        source.seek(0)
        with subprocess.Popen(
            ["xclip", "-quiet", "-selection", "clipboard", "-in"],
            stdin=source, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ) as owner:
            try:
                yield owner
            finally:
                if owner.poll() is None:
                    owner.terminate()
                try:
                    owner.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    owner.kill()
                    owner.wait(timeout=3)


def entry_click_point(bounds, size):
    """GTK window-relative coordinates must be inside the exact mapped dialog."""
    x, y, width, height = bounds
    window_width, window_height = size
    cx, cy = x + width // 2, y + height // 2
    if not (width > 0 and height > 0 and 0 <= cx < window_width and 0 <= cy < window_height):
        raise AssertionError(f"Editable center ({cx}, {cy}) from {bounds} outside dialog {size}")
    return cx, cy


def click_entry(entry, dialog, window_coords):
    geometry = subprocess.check_output(
        ["xdotool", "getwindowgeometry", "--shell", dialog], text=True, timeout=3,
    )
    values = dict(line.split("=", 1) for line in geometry.splitlines() if "=" in line)
    rect = entry.queryComponent().getExtents(window_coords)
    x, y = entry_click_point(
        (rect.x, rect.y, rect.width, rect.height),
        (int(values["WIDTH"]), int(values["HEIGHT"])),
    )
    subprocess.run(
        ["xdotool", "mousemove", "--window", dialog, str(x), str(y), "click", "1"],
        check=True, timeout=5,
    )
    return x, y


def paste_exact_fixture(wait, location, target, dialog, window_coords):
    """Require clipboard ownership and exact focused-entry text; never submit."""
    payload = target.encode("utf-8")
    stage = "focus"
    last_length = last_read_length = click_point = original = None

    def same_entry():
        current = location()
        return current if current is not None and current == original else None

    def exact_text():
        nonlocal last_length, last_read_length
        last_read_length = None
        entry = same_entry()
        if entry is None:
            return False
        editable = entry.queryText()
        # Use AT-SPI's actual character count as an explicit exclusive end.
        # A valid range distinguishes an empty entry from an empty Text reply
        # and avoids comparing a prefix when unexpected text is appended.
        last_length = editable.characterCount
        if last_length != len(target):
            return False
        actual = editable.getText(0, last_length)
        last_read_length = len(actual)
        return actual == target

    try:
        original = wait(location)
        stage = "click-entry"
        click_point = click_entry(original, dialog, window_coords)
        stage = "confirm-focus"
        wait(same_entry)
        if exact_text():
            raise AssertionError("Fixture path already present before keyboard paste")
        stage = "clipboard"
        with clipboard(payload) as owner:
            def selection_ready():
                assert owner.poll() is None, "X11 clipboard owner exited early"
                result = subprocess.run(
                    ["xclip", "-selection", "clipboard", "-out", "-target", "UTF8_STRING"],
                    capture_output=True, timeout=3, check=False,
                )
                return result.returncode == 0 and result.stdout == payload

            wait(selection_ready)
            stage = "paste"
            # Send one native paste, on the current editable below this dialog.
            wait(same_entry)
            subprocess.run(
                ["xdotool", "key", "--clearmodifiers", "ctrl+a", "ctrl+v"],
                check=True, timeout=5,
            )
            wait(exact_text)
        return original
    except (AssertionError, subprocess.SubprocessError, OSError) as error:
        try:
            raw_focus = subprocess.run(
                ["xdotool", "getwindowfocus", "-f"], capture_output=True,
                text=True, timeout=3, check=False,
            ).stdout.strip()
        except (subprocess.SubprocessError, OSError):
            raw_focus = "unavailable"
        raise AssertionError(
            f"Chooser path not confirmed: stage={stage}, dialog={dialog}, "
            f"raw_focus={raw_focus!r}, click_point={click_point}, "
            f"atspi_chars={last_length}, returned_chars={last_read_length}, expected_chars={len(target)}"
        ) from error


def submission_witness(location, original, target, dialog):
    """Bounded observation; never expose the fixture path or editable text."""
    entry = location()
    same_entry = original is not None and entry is not None and entry == original
    count = exact = None
    if same_entry:
        text = entry.queryText()
        count = text.characterCount
        exact = count == len(target) and text.getText(0, count) == target
    # Observe X11 focus last, immediately before the sole native key event.
    focus = subprocess.run(
        ["xdotool", "getwindowfocus", "-f"], capture_output=True, text=True,
        timeout=3, check=False,
    )
    raw_focus = focus.stdout.strip() if focus.returncode == 0 else None
    return {
        "dialog": dialog, "raw_focus": raw_focus,
        "same_entry": same_entry, "chars": count, "target_chars": len(target),
        "exact": exact,
    }


def submit_exact_fixture(location, original, target, dialog):
    """One native Return only after the post-paste receiver is still exact."""
    witness = submission_witness(location, original, target, dialog)
    if not (witness["raw_focus"] == dialog and witness["same_entry"] and witness["exact"]):
        raise AssertionError(f"Chooser submit receiver not confirmed: {witness}")
    subprocess.run(["xdotool", "key", "Return"], check=True, timeout=5)
    return witness
