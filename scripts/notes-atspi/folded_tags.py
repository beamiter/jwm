"""Long repeated cased-tag and matched normalized lower-case X11 control."""
import argparse
import json
import os
from pathlib import Path
from types import SimpleNamespace

import repeated_tags as repeated
import saturated_tags as shared

COUNTS = repeated.COUNTS
expected_indices = repeated.expected_indices
SUCCESS = "notes-folded-tags-order-editor-and-replacement-observed"
CONTROL_SUCCESS = "notes-normalized-tags-control-order-editor-and-replacement-observed"

CASE_SEEDS = (
    "#Rust #TAG ",
    "#Rust #ΣΟΣ #İ #Kelvin ",
    "#Rust #TAG #İ #ΣΟΣ `#hidden` ",
    "#Rust #Other #TÄG #Kelvin ",
)
LOWER_SEEDS = (
    "#rust #tag ",
    "#rust #σος #i\u0307 #kelvin ",
    "#rust #tag #i\u0307 #σος `#hidden` ",
    "#rust #other #täg #kelvin ",
)
REPEATS = (4096, 3072, 2048, 3072)


def identity(p, index):
    if index < 2:
        return repeated.identity(p, index)
    return f"bulk-{index:04}.txt", f"JWM Folded note {index:04}"


def fixture(control=False):
    return SimpleNamespace(
        COUNTS=COUNTS, identity=identity, expected_indices=expected_indices,
        SUCCESS=CONTROL_SUCCESS if control else SUCCESS,
        FIXTURE_KEY="normalized_tags_control" if control else "folded_tags_fixture",
        STALE_OPEN_QUERY="tag:rust", STALE_OPEN_ROW=1, STALE_QUERY="tag:tag",
    )


def content(p, index, control=False):
    _, title = identity(p, index)
    kind = index % 4
    warm = p.EMPTY_FILTER_TERM + "\n" if index == 0 else ""
    seed = (LOWER_SEEDS if control else CASE_SEEDS)[kind]
    comment = "\n<!-- jwm-tags: comment -->\n" if kind == 2 else ""
    return (title + "\n" + warm + seed * REPEATS[kind] + comment).encode("utf8")


def write_fixture(p, root, control=False):
    for index in range(128):
        path = root / identity(p, index)[0]
        path.write_bytes(content(p, index, control))
        stamp = 1700010000 - index
        os.utime(path, (stamp, stamp))


def verify_fixture(p, original, control=False):
    expected = {identity(p, i)[0]: content(p, i, control) for i in range(128)}
    if original != expected:
        raise p.ProbeError("folded-tags-fixture-mismatch")
    for index in range(128):
        raw = original[identity(p, index)[0]]
        seed = (LOWER_SEEDS if control else CASE_SEEDS)[index % 4].encode("utf8")
        if len(raw) < 1024 or raw.count(seed) != REPEATS[index % 4]:
            raise p.ProbeError("folded-tags-admission-mismatch")
        # Each cased seed repeats an exact uppercase #Rust within the first
        # eight candidates and 256 bytes, even after the title/warmup line.
        # Normalized control cannot contain a cased inline spelling.
        prefix = raw[:256].decode("utf8", errors="ignore")
        if (prefix.count("#Rust") >= 2) == control:
            raise p.ProbeError("folded-tags-prefix-mismatch")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("receipts", nargs=4, type=Path)
    parser.add_argument("--baseline-sha", required=True)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--control", action="store_true")
    opt = parser.parse_args()
    result = shared.summarize([json.loads(path.read_text()) for path in opt.receipts],
                              opt.baseline_sha, opt.candidate_sha, fixture(opt.control))
    result["workload"] = "normalized-tags-control" if opt.control else "repeated-cased-tags"
    with opt.output.open("x", encoding="utf8") as stream:
        stream.write(json.dumps(result, indent=2, allow_nan=False) + "\n")
    print(json.dumps(result["metrics_ms"]))
