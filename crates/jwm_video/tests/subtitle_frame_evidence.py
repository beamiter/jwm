"""Passive bounded evidence for an already-failed first frame observation."""
from pathlib import Path
import time

FOLLOWUPS = (0.0, 0.2)


def observe_late_frames(*, window, expected_pid, directory, name, owner, screenshot,
                        classify, state, sleep=time.sleep, clock=time.monotonic_ns):
    """Do not send input or alter the original decision; return observations.

    The screenshot function is permitted to read only the exact owned XID.
    Require the same owner both before and after capture, and never replace
    an existing evidence file. A changed owner ends this diagnostic.
    """
    result = []
    directory = Path(directory)
    for index, delay in enumerate(FOLLOWUPS, 1):
        record = {"index": index}
        result.append(record)
        target = directory / f"{name}-frame-followup-{index}.png"
        started_capture = False
        try:
            sleep(delay)
            record["start_ns"] = clock()
            record["owner_before"] = owner(window) == expected_pid
            if not record["owner_before"]:
                break
            if target.exists():
                raise FileExistsError
            started_capture = True
            screenshot(window, target)
            record["end_ns"] = clock()
            record["owner_after"] = owner(window) == expected_pid
            if not record["owner_after"]:
                target.unlink(missing_ok=True)
                break
            frame, white = classify(target)
            record.update(frame_band=frame, white_video=white, **state())
        except Exception as error:
            record["error_type"] = type(error).__name__
            # Unproven ownership must not archive a partial screenshot.
            if started_capture and record.get("owner_after") is not True:
                target.unlink(missing_ok=True)
            break
    return result
