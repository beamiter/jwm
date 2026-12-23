"""Independent, test-only evidence for the frame shown before capturing A or B."""
FRAME_NS = 40_000_000
FRAME_COUNT = 100


def observe_seek_frame(target_ns, source_id, started_ns, now, is_owned, sample, *, read_state=None):
    """Return a receipt only for the independently selected target on the same owner."""
    frame, remainder = divmod(target_ns, FRAME_NS)
    if remainder or not 0 <= frame < FRAME_COUNT:
        raise ValueError("seek target is not a marked 25 fps fixture frame")
    if not is_owned():
        raise RuntimeError("capture Video owner changed before frame sampling")
    def paused_track():
        state = read_state()
        if state.get("PlaybackStatus") != "Paused" or state.get("Position") != target_ns // 1000:
            return None
        return state.get("Metadata", {}).get("mpris:trackid")

    track = paused_track() if read_state is not None else None
    if read_state is not None and not track:
        return None
    before = now()
    observed = sample()
    after = now()
    if not is_owned():
        raise RuntimeError("capture Video owner changed during frame sampling")
    if read_state is not None and paused_track() != track:
        return None
    if before < started_ns or after < before:
        raise RuntimeError("capture frame sample has an invalid time interval")
    if observed != (frame, source_id):
        return None
    return {
        "frame": frame, "source": source_id,
        "sample_start_ns_after_seek": before - started_ns,
        "sample_end_ns_after_seek": after - started_ns,
        "scope": "first matching X11 window capture observed before mark input, not first paint",
    }
