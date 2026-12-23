"""Independent, test-only evidence for the frame shown before capturing A or B."""
from copy import deepcopy

FRAME_NS = 40_000_000
FRAME_COUNT = 100


class FrameWitnessEvidence:
    """Bound observations to first/last numeric snapshots for four fixture stages."""

    STAGES = ("set_a", "set_b", "first_return", "second_return")
    OUTCOMES = ("waiting_player", "seek_state_ready", "seek_state_wait", "pre_state_mismatch",
                "post_state_mismatch", "owner_before", "owner_after", "capture_error",
                "clock_error", "unrecognizable", "wrong_marker", "matched",
                "matched_waiting_controls", "observer_error")

    def __init__(self):
        self.stage = None
        self.stages = {}

    def begin(self, stage, target_ns):
        if stage not in self.STAGES or stage in self.stages:
            raise ValueError("invalid or repeated frame witness stage")
        self.stage = stage
        self.stages[stage] = {"expected_frame": target_ns // FRAME_NS, "expected_source": 0,
                              "counts": {}, "first": None, "last": None, "last_by_outcome": {},
                              "completed": False}

    def poll(self, observe):
        details = {"outcome": "waiting_player"}
        try:
            return observe(details)
        except Exception:
            # Keep specific capture/ownership failures; never retain exception text.
            if details["outcome"] not in ("capture_error", "owner_before", "owner_after", "clock_error"):
                details["outcome"] = "observer_error"
            raise
        finally:
            stage = self.stages[self.stage]
            key = details["outcome"]
            if key not in self.OUTCOMES:
                key = details["outcome"] = "observer_error"
            stage["counts"][key] = stage["counts"].get(key, 0) + 1
            snapshot = deepcopy(details)
            if stage["first"] is None:
                stage["first"] = snapshot
            stage["last"] = snapshot
            stage["last_by_outcome"][key] = snapshot

    def complete(self):
        self.stages[self.stage]["completed"] = True

    def report(self):
        return {"stage": self.stage, "stages": self.stages}


def state_bits(state, target_us, track_id):
    """No raw track identifiers or other media metadata enter the diagnostic."""
    pos = state.get("Position")
    return {"paused": state.get("PlaybackStatus") == "Paused",
            "position_us": pos if type(pos) is int and 0 <= pos <= FRAME_COUNT * FRAME_NS // 1000 else None,
            "position_matches": pos == target_us,
            "track_matches": bool(track_id) and state.get("Metadata", {}).get("mpris:trackid") == track_id}


def observe_seek_frame(target_ns, source_id, started_ns, now, is_owned, sample, *, read_state=None, details=None):
    """Return a receipt only for the independently selected target on the same owner."""
    frame, remainder = divmod(target_ns, FRAME_NS)
    if remainder or not 0 <= frame < FRAME_COUNT:
        raise ValueError("seek target is not a marked 25 fps fixture frame")
    def record(outcome):
        if details is not None:
            details["outcome"] = outcome

    owned_before = is_owned()
    if details is not None:
        details["owned_before"] = bool(owned_before)
    if not owned_before:
        record("owner_before")
        raise RuntimeError("capture Video owner changed before frame sampling")
    def paused_track(phase, expected=None):
        state = read_state()
        if details is not None:
            details[phase] = state_bits(state, target_ns // 1000, expected or state.get("Metadata", {}).get("mpris:trackid"))
        if state.get("PlaybackStatus") != "Paused" or state.get("Position") != target_ns // 1000:
            return None
        return state.get("Metadata", {}).get("mpris:trackid")

    track = paused_track("pre_state") if read_state is not None else None
    if read_state is not None and not track:
        record("pre_state_mismatch")
        return None
    before = now()
    record("capture_error")
    observed = sample()
    record("sampled")
    if details is not None and observed is not None:
        details["observed_frame"], details["observed_source"] = observed
    after = now()
    owned_after = is_owned()
    if details is not None:
        details["owned_after"] = bool(owned_after)
    if not owned_after:
        record("owner_after")
        raise RuntimeError("capture Video owner changed during frame sampling")
    if read_state is not None and paused_track("post_state", track) != track:
        record("post_state_mismatch")
        return None
    if before < started_ns or after < before:
        record("clock_error")
        raise RuntimeError("capture frame sample has an invalid time interval")
    if details is not None:
        details["sample_start_ns"] = before - started_ns
        details["sample_end_ns"] = after - started_ns
    if observed != (frame, source_id):
        record("unrecognizable" if observed is None else "wrong_marker")
        return None
    record("matched")
    return {
        "frame": frame, "source": source_id,
        "sample_start_ns_after_seek": before - started_ns,
        "sample_end_ns_after_seek": after - started_ns,
        "scope": "first matching X11 window capture observed before mark input, not first paint",
    }
