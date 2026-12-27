"""Strict evidence validation for the two instrumented Music builds."""
import math
import re
import statistics

ORDER = ("baseline", "candidate", "candidate", "baseline") * 3
PREFIX = "MUSIC_QUERY_TEST "


def parse_trace(lines):
    events, worker = [], None
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        fields = line[len(PREFIX):].split()
        if len(fields) == 1 and fields[0] in ("vm", "stale"):
            if worker is None:
                raise ValueError("orphan SQLite callback")
            events.append((fields[0], worker))
        elif len(fields) == 2 and fields[0] in ("start", "finish", "rendered", "requested"):
            kind, value = fields
            generation = int(value)
            if kind == "start":
                if worker is not None:
                    raise ValueError("overlapping query worker")
                worker = generation
            elif kind == "finish":
                if worker != generation:
                    raise ValueError("misbound finish")
                worker = None
            events.append((kind, generation))
        else:
            raise ValueError("invalid trace event")
    return events


def validate_overlap(events, broad, latest):
    if latest <= broad:
        raise ValueError("generation did not advance")
    def once(kind, generation):
        matches = [i for i, event in enumerate(events) if event == (kind, generation)]
        if len(matches) != 1:
            raise ValueError(f"missing or duplicate {kind} {generation}")
        return matches[0]
    requested, start, vm, stale, finish = (
        once(kind, broad) for kind in ("requested", "start", "vm", "stale", "finish")
    )
    requested_latest, start_latest, finish_latest, rendered_latest = (
        once(kind, latest) for kind in ("requested", "start", "finish", "rendered")
    )
    # The UI stores the new generation before printing requested; the old
    # worker may log stale just before that print. Both must follow the
    # observed old VM entry. Never accept a completed/cached broad query.
    if not (requested < start < vm < stale < finish < rendered_latest
            and vm < requested_latest < start_latest < finish_latest < rendered_latest
            and finish < start_latest):
        raise ValueError("active SQLite overlap not demonstrated")
    if ("rendered", broad) in events:
        raise ValueError("obsolete broad query was rendered")
    if any(kind == "rendered" and generation < latest
           for kind, generation in events[requested_latest:]):
        raise ValueError("obsolete result rendered after latest input")


def summarize(receipts):
    if tuple(item["variant"] for item in receipts) != ORDER:
        raise ValueError("incomplete or reordered trials")
    digests = {item["catalog_sha256"] for item in receipts}
    if len(digests) != 1 or not re.fullmatch(r"[0-9a-f]{64}", next(iter(digests))):
        raise ValueError("catalog fixture changed")
    for item in receipts:
        if (item["tracks"] != 100_000 or item["queue_exact"] is not True or item["catalog_exact"] is not True
                or item["normal_rows"] != 50 or item["latest_rows"] != 1
                or not 0 < item["initial_queue_id"] < item["added_queue_id"]):
            raise ValueError("identity or fixture gate failed")
        validate_overlap([tuple(e) for e in item["events"]], item["broad"], item["latest"])
        for key in ("normal_ms", "superseded_ms"):
            if not math.isfinite(item[key]) or item[key] <= 0:
                raise ValueError("invalid latency")
    return {
        variant: {
            key: {"samples": len(values), "p50": statistics.median(values),
                  "p95": sorted(values)[math.ceil(.95 * len(values)) - 1]}
            for key in ("normal_ms", "superseded_ms")
            for values in [[r[key] for r in receipts if r["variant"] == variant]]
        } for variant in ("baseline", "candidate")
    }
