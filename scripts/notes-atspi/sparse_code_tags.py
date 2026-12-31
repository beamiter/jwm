"""Long sparse-code tag search and separate dense-code control."""
import argparse
import json
import os
from pathlib import Path
from types import SimpleNamespace

import repeated_tags as repeated
import saturated_tags as shared

COUNTS = repeated.COUNTS
expected_indices = repeated.expected_indices
SUCCESS = "notes-sparse-code-tags-order-editor-and-replacement-observed"
CONTROL_SUCCESS = "notes-dense-code-control-order-editor-and-replacement-observed"
ORDINARY = "ordinary line with 中文 and metadata.\n" * 2048
DENSE = "ordinary line `#hidden` #actual\n" * 4096


def identity(p, index):
    if index < 2:
        return repeated.identity(p, index)
    return f"bulk-{index:04}.txt", f"JWM Code Span note {index:04}"


def fixture(control=False):
    return SimpleNamespace(
        COUNTS=COUNTS, identity=identity, expected_indices=expected_indices,
        SUCCESS=CONTROL_SUCCESS if control else SUCCESS,
        FIXTURE_KEY="dense_code_control" if control else "sparse_code_tags_fixture",
        STALE_OPEN_QUERY="tag:rust", STALE_OPEN_ROW=1, STALE_QUERY="tag:tag",
    )


def content(p, index, control=False):
    _, title = identity(p, index)
    kind = index % 4
    warm = p.EMPTY_FILTER_TERM + "\n" if index == 0 else ""
    if control or kind == 3:
        body = DENSE + "#rust"
        if kind in (0, 2):
            body += " #tag"
        if kind == 2:
            body += "\n<!-- jwm-tags: comment -->"
    elif kind == 0:
        body = f"`#hidden` #rust #tag\n{ORDINARY}\n~~~rust\n#hidden\n~~~\n{ORDINARY}\n#late"
    elif kind == 1:
        body = f"`#hidden` #rust\n{ORDINARY}\n~~~\n#hidden\n~~~\n{ORDINARY}"
    else:
        body = f"~~~\n#hidden\n~~~\n{ORDINARY}\n<!-- jwm-tags: comment -->\n{ORDINARY}\n#rust #tag"
    return (title + "\n" + warm + body).encode("utf8")


def write_fixture(p, root, control=False):
    for i in range(128):
        path = root / identity(p, i)[0]
        path.write_bytes(content(p, i, control))
        stamp = 1700010000 - i
        os.utime(path, (stamp, stamp))


def verify_fixture(p, original, control=False):
    if original != {identity(p, i)[0]: content(p, i, control) for i in range(128)}:
        raise p.ProbeError("sparse-code-fixture-mismatch")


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
    result["workload"] = "dense-code-control" if opt.control else "sparse-code-tags"
    with opt.output.open("x", encoding="utf8") as stream:
        stream.write(json.dumps(result, indent=2, allow_nan=False) + "\n")
    print(json.dumps(result["metrics_ms"]))
