"""Below-cap repeated tag and separate sparse/short X11 control workloads."""
import argparse
import json
import os
from pathlib import Path
from types import SimpleNamespace

import saturated_tags as shared

COUNTS = {"tag:rust": 128, "tag:tag": 64, "tag:hidden": 0, "tag:comment": 32}
SUCCESS = "notes-repeated-tags-order-editor-and-replacement-observed"
CONTROL_SUCCESS = "notes-sparse-tags-control-order-editor-and-replacement-observed"
SEEDS = (
    "#rust #notes #开发 #tag ",
    "#Rust #NOTES #开发 #İ #K #rust ",
    "#rust #notes #开发 #tag ",
    "`#hidden` #rust #notes #开发 ",
)
REPEATS = (3072, 2048, 3072, 2048)


def identity(p, index):
    if index == 0:
        return "a.txt", p.INITIAL
    if index == 1:
        return "z.txt", p.TARGET
    return f"bulk-{index:04}.txt", f"JWM Repeated note {index:04}"


def expected_indices(query):
    return [i for i in range(128) if query == "tag:rust"
            or (query == "tag:tag" and i % 4 in (0, 2))
            or (query == "tag:comment" and i % 4 == 2)]


def fixture(control=False):
    return SimpleNamespace(COUNTS=COUNTS, identity=identity, expected_indices=expected_indices,
        SUCCESS=CONTROL_SUCCESS if control else SUCCESS,
        FIXTURE_KEY="sparse_tags_control" if control else "repeated_tags_fixture",
        STALE_OPEN_QUERY="tag:rust", STALE_OPEN_ROW=1, STALE_QUERY="tag:tag")


def content(p, index, control=False):
    _, title = identity(p, index)
    kind = index % 4
    warm = p.EMPTY_FILTER_TERM + "\n" if index == 0 else ""
    if control:
        # Alternate short (<1024 B) and long sparse controls within every
        # class. The visible tag names/counts are identical to the dense set.
        filler = "ordinary body 中文, no markup.\n" * (2048 if index % 8 >= 4 else 2)
        body = filler + SEEDS[kind]
    else:
        body = SEEDS[kind] * REPEATS[kind]
    comment = "\n<!-- jwm-tags: comment -->\n" if kind == 2 else ""
    return (title + "\n" + warm + body + comment).encode("utf8")


def write_fixture(p, root, control=False):
    for i in range(128):
        path = root / identity(p, i)[0]
        path.write_bytes(content(p, i, control))
        stamp = 1700010000 - i
        os.utime(path, (stamp, stamp))


def verify_fixture(p, original, control=False):
    for i in range(128):
        name, _ = identity(p, i)
        raw = original.get(name)
        if raw != content(p, i, control):
            raise p.ProbeError("repeated-tags-fixture-mismatch")
        # Each seed has at least three valid visible names and at most six;
        # the dense repetition crosses the 64-candidate admission but never
        # has 64 distinct names. Inline code's hidden tag is not visible.
        count = raw.count(SEEDS[i % 4].encode("utf8"))
        if control:
            if count != 1 or (len(raw) >= 1024) != (i % 8 >= 4):
                raise p.ProbeError("sparse-tags-control-admission-mismatch")
        elif len(raw) < 1024 or count != REPEATS[i % 4] or 3 * count <= 64:
            raise p.ProbeError("repeated-tags-admission-mismatch")
    if len(original) != 128:
        raise p.ProbeError("repeated-tags-fixture-count")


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
    result["workload"] = "sparse-short-control" if opt.control else "below-cap-repeated"
    opt.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result["metrics_ms"]))
