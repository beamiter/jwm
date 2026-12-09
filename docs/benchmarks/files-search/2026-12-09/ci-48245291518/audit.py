#!/usr/bin/env python3
"""Replay the normalized 32 paired first-open observations."""
import hashlib
import json
import math
import statistics
from collections import defaultdict
from pathlib import Path


def summary(values):
    return {
        "p50_ms": round(statistics.median(values), 3),
        "p95_ms": round(sorted(values)[math.ceil(0.95 * len(values)) - 1], 3),
    }


def audit(source):
    payload = json.loads(source.read_text(encoding="utf-8"))
    assert payload["schema"] == 1 and len(payload["rows"]) == 64
    expected = {
        "alpha": hashlib.sha256(b"alpha-proof-4701\n").hexdigest(),
        "beta": hashlib.sha256(b"beta-proof-7193\n").hexdigest(),
    }
    pairs = defaultdict(list)
    stages = defaultdict(list)
    for pair, app, target, first, query, select, opened, paint, actions, sha in payload["rows"]:
        assert 1 <= pair <= 32 and 0 < query < select < opened < paint
        assert sha == expected[target] and actions == {"jwm-files": 5, "folio": 4}[app]
        pairs[pair].append((app, target, first, paint))
        stages[app].append((paint, query, select - query, opened - select, paint - opened))
    delta = []
    for pair, entries in pairs.items():
        first = "jwm-files" if (pair - 1) % 4 in (0, 3) else "folio"
        target = "alpha" if pair % 2 else "beta"
        assert len(entries) == 2 and {entry[0] for entry in entries} == {"jwm-files", "folio"}
        assert entries[0][0] == first
        assert all(entry[1:3] == (target, first) for entry in entries)
        by_app = {entry[0]: entry[-1] for entry in entries}
        delta.append((by_app["jwm-files"] - by_app["folio"]) / 1_000_000)
    assert set(pairs) == set(range(1, 33))
    labels = ("total", "before_query", "query_to_selection", "selection_to_open", "open_to_paint")
    result = {
        app: {label: summary([ns / 1_000_000 for ns in values])
              for label, values in zip(labels, zip(*samples))}
        for app, samples in stages.items()
    }
    result["paired"] = {
        "observations": len(delta),
        "jwm_faster": sum(value < 0 for value in delta),
        "folio_faster": sum(value > 0 for value in delta),
        "median_jwm_minus_folio_ms": round(statistics.median(delta), 3),
    }
    return result


if __name__ == "__main__":
    print(json.dumps(audit(Path(__file__).with_name("samples.json")), indent=2))
