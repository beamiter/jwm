"""Deliver a fixture path through GTK's native X11 paste binding."""
from contextlib import contextmanager
import subprocess
import tempfile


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


def paste_exact_fixture(wait, location, target, dialog):
    """Require clipboard ownership and exact focused-entry text; never submit."""
    payload = target.encode("utf-8")
    stage = "focus"
    last_length = None

    def exact_text():
        nonlocal last_length
        entry = location()
        if entry is not None:
            actual = entry.getText(0, -1)
            last_length = len(actual)
            return actual == target
        return False

    try:
        wait(location)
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
            wait(location)
            subprocess.run(
                ["xdotool", "key", "--clearmodifiers", "ctrl+a", "ctrl+v"],
                check=True, timeout=5,
            )
            wait(exact_text)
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
            f"raw_focus={raw_focus!r}, observed_chars={last_length}, expected_chars={len(target)}"
        ) from error
