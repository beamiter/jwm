"""Private X11 saturated-inline-tag fixture, separate from existing gates."""
import argparse
import json
import math
import os
from pathlib import Path
import statistics
import sys
import time

COUNTS = {"tag:t0": 128, "tag:t63": 96, "tag:late": 0, "tag:comment": 32}
SUCCESS = "notes-saturated-tags-order-editor-and-replacement-observed"
FIXTURE_KEY = "saturated_tags_fixture"
STALE_OPEN_QUERY = "tag:t63"
STALE_OPEN_ROW = 0
STALE_QUERY = "tag:t0"
ORDER = ("baseline", "candidate", "candidate", "baseline")
PREFIX = "".join(f"#t{i} " for i in range(64))
BODY = "#t0 #late #中文 #İ #K #ignored " * 2048


def identity(p, index):
    if index == 0:
        return "a.txt", p.INITIAL
    if index == 1:
        return "z.txt", p.TARGET
    return f"bulk-{index:04}.txt", f"JWM Saturated note {index:04}"


def content(p, index):
    _, title = identity(p, index)
    warm = p.EMPTY_FILTER_TERM + "\n" if index == 0 else ""
    comment = "\n<!-- jwm-tags: comment -->\n" if index % 4 == 0 else ""
    return (title + "\n" + warm + PREFIX + BODY + comment).encode("utf8")


def write_fixture(p, root):
    for index in range(128):
        path = root / identity(p, index)[0]
        path.write_bytes(content(p, index))
        stamp = 1700010000 - index
        os.utime(path, (stamp, stamp))


def verify_fixture(p, original):
    expected = {identity(p, i)[0]: content(p, i) for i in range(128)}
    if original != expected:
        raise p.ProbeError("saturated-tags-fixture-mismatch")


def expected_indices(query):
    return [i for i in range(128) if query == "tag:t0"
            or (query == "tag:t63" and i % 4 != 0)
            or (query == "tag:comment" and i % 4 == 0)]


def records(trace, offset, count):
    with trace.open("rb") as stream:
        stream.seek(offset)
        for line in stream:
            if not line.endswith(b"\n") or not line.startswith(b"JWM_NOTES_SEARCH "):
                continue
            record = json.loads(line.removeprefix(b"JWM_NOTES_SEARCH "))
            if (all(type(record.get(k)) is int and record[k] == v for k, v in
                    dict(matches=count, observed=128, reused=128, read_files=0).items())
                    and record.get("fts_used") is False and "fallback" in record
                    and record["fallback"] is None):
                yield record


def check(p, atspi, current, window, send, transport_error, notebook,
          samples, clipboard, trace, set_clipboard, fixture=None):
    fixture = fixture or sys.modules[__name__]
    roles = atspi.Role
    fields = {roles.ENTRY, roles.TEXT, roles.DOCUMENT_TEXT}
    groups = {getattr(roles, r) for r in ("PANEL", "SECTION", "GROUPING") if hasattr(roles, r)}
    buttons = {roles.PUSH_BUTTON, roles.LIST_ITEM}

    def tree(fn):
        return p.conflict_tree_snapshot(current, fn, transport_error)

    def require(fn, error, seconds=10):
        result = p.wait(fn, seconds)
        if result is None:
            raise p.ProbeError(error)
        return result

    def focus(name):
        return tree(lambda root: (node is not None and
                    node.get_state_set().contains(atspi.StateType.FOCUSED))
                    if (node := p.named(root, name, fields, fresh=True)) else False)

    def rows(root, indices):
        group = p.named(root, "搜索结果", groups, fresh=True)
        if group is None:
            return None
        visible = list(p.children(group, fresh=True))
        if not indices:
            return True if not visible else None
        if not 2 <= len(visible) <= len(indices):
            return None
        labels = [fixture.identity(p, i)[1] for i in indices[:len(visible)]]
        positions = []
        for node, title in zip(visible, labels):
            node.clear_cache()
            if (node.get_role() not in buttons or node.get_name() != title
                    or not node.get_state_set().contains(atspi.StateType.SHOWING)):
                return None
            action = node.get_action_iface()
            if action is None or not 0 <= action.get_n_actions() <= 16 or sum(
                    action.get_action_name(i).casefold() in p.ACTION_NAMES
                    for i in range(action.get_n_actions())) != 1:
                return None
            component = node.get_component_iface()
            if component is None:
                return None
            rect = component.get_extents(atspi.CoordType.WINDOW)
            if rect.width <= 0 or rect.height <= 0:
                return None
            positions.append(rect.y)
        if any(a >= b for a, b in zip(positions, positions[1:])):
            return None
        return visible

    require(lambda: tree(lambda root: rows(root, list(range(128)))),
            "saturated-tags-initial-order-missing", 25)
    send("key", "ctrl+f")
    require(lambda: focus(p.SEARCH), "saturated-tags-search-not-focused")
    send("type", "--delay", "0", "--", p.EMPTY_FILTER_TERM)
    require(lambda: tree(lambda root: p.named(root, p.INITIAL, buttons, fresh=True)
            if (g := p.named(root, "搜索结果", groups, fresh=True)) is not None
            and g.get_child_count() == 1 else None), "saturated-tags-warmup-not-settled", 25)

    def query(q):
        send("key", "ctrl+f")
        require(lambda: focus(p.SEARCH), "saturated-tags-search-not-focused")
        set_clipboard(q)
        require(lambda: clipboard() == q.encode("ascii"), "saturated-tags-clipboard", 3)
        offset = trace.stat().st_size
        started = time.monotonic_ns()
        send("key", "ctrl+a", "ctrl+v")
        deadline = time.monotonic() + 15
        indices = fixture.expected_indices(q)
        while time.monotonic() < deadline:
            found = list(records(trace, offset, fixture.COUNTS[q]))
            result = tree(lambda root: rows(root, indices))
            if len(found) > 1:
                raise p.ProbeError("saturated-tags-duplicate-completion")
            if len(found) == 1 and result is not None:
                elapsed = (time.monotonic_ns() - started) / 1e6
                worker = found[0].get("elapsed_ms")
                if type(worker) not in (int, float) or not math.isfinite(worker) or not 0 < worker <= elapsed:
                    raise p.ProbeError("saturated-tags-invalid-worker-time")
                return result, dict(matches=fixture.COUNTS[q], visible_to_actionable_ms=elapsed,
                                    worker_ms=worker)
            time.sleep(.005)
        raise p.ProbeError("saturated-tags-generation-not-settled")

    def open_exact(node, index):
        file, title = fixture.identity(p, index)
        if not p.activate(node):
            raise p.ProbeError("saturated-tags-action-rejected")
        require(lambda: window(title) and focus(p.EDITOR),
                "saturated-tags-editor-not-focused")
        send("key", "ctrl+a", "ctrl+c")
        require(lambda: clipboard() == (notebook / file).read_bytes(),
                "saturated-tags-editor-bytes-differ", 3)
        send("key", "Right")

    for cycle in range(4):
        sample = {}
        for q in fixture.COUNTS:
            result, timing = query(q)
            sample[q] = timing
            if fixture.COUNTS[q]:
                # Verify a row that is not simply the initial editor.
                open_exact(result[1], fixture.expected_indices(q)[1])
        if cycle:
            samples.append(sample)
    # Explicit same-name/same-byte inode replacement after capturing its
    # actionable row. Keep a different known editor open as the witness.
    result, _ = query(fixture.STALE_OPEN_QUERY)
    open_exact(result[fixture.STALE_OPEN_ROW], 1)
    result, _ = query(fixture.STALE_QUERY)
    source = notebook / "a.txt"
    held = notebook.parent.parent / "held-original-a.txt"
    original = source.read_bytes()
    source.rename(held)
    source.write_bytes(original)
    if source.stat().st_ino == held.stat().st_ino:
        raise p.ProbeError("saturated-tags-invalid-replacement")
    try:
        rejected = not p.activate(result[0])
    except transport_error as error:
        if not p.retired_atspi_node(error):
            raise
        rejected = True
    if not rejected:
        require(lambda: tree(lambda root: p.named(root, "备忘录对话框", {roles.DIALOG}, fresh=True)),
                "saturated-tags-stale-action-not-rejected", 5)
    if not window(p.TARGET) or source.read_bytes() != original or held.read_bytes() != original:
        raise p.ProbeError("saturated-tags-stale-action-changed-source")
    return fixture.SUCCESS


def write_receipt(path, result, expected=SUCCESS):
    """Separate successful probe data from D-Bus/Xvfb and AT-SPI messages."""
    if result.get("outcome") != expected:
        raise ValueError("only successful saturated-tag probes produce a receipt")
    with path.open("x", encoding="utf8") as stream:
        stream.write(json.dumps(result, allow_nan=False) + "\n")


def summarize(receipts, baseline, candidate, fixture=None):
    fixture = fixture or sys.modules[__name__]
    if len(receipts) != 4 or baseline == candidate or any(
            len(s) != 40 or any(c not in "0123456789abcdef" for c in s)
            for s in (baseline, candidate)):
        raise ValueError("require distinct exact sources and ABBA sessions")
    result = dict(baseline_sha=baseline, candidate_sha=candidate, order=ORDER,
                  scope="private X11 pasted query to exact ordered actionable viewport or empty group; not physical scanout",
                  sessions=receipts, metrics_ms={})
    for variant, receipt in zip(ORDER, receipts):
        if (receipt.get("variant") != variant or receipt.get("outcome") != fixture.SUCCESS
                or receipt.get("backend") != "x11" or receipt.get("notes") != 128
                or receipt.get("gtk_positive_control") != "action-observed"
                or receipt.get(fixture.FIXTURE_KEY) is not True
                or receipt.get("warm_index") is not True
                or len(receipt.get("samples", [])) != 3):
            raise ValueError("incomplete saturated tag session")
        for sample in receipt["samples"]:
            if set(sample) != set(fixture.COUNTS):
                raise ValueError("missing query")
            for q, entry in sample.items():
                if (set(entry) != {"matches", "visible_to_actionable_ms", "worker_ms"}
                        or type(entry["matches"]) is not int or entry["matches"] != fixture.COUNTS[q]
                        or any(type(entry[k]) not in (int, float) or not math.isfinite(entry[k])
                               or entry[k] <= 0 for k in ("worker_ms", "visible_to_actionable_ms"))
                        or entry["worker_ms"] > entry["visible_to_actionable_ms"]):
                    raise ValueError("invalid sample")
    for q in fixture.COUNTS:
        result["metrics_ms"][q] = {}
        for variant in ("baseline", "candidate"):
            result["metrics_ms"][q][variant] = {}
            for metric in ("worker_ms", "visible_to_actionable_ms"):
                values = sorted(s[q][metric] for r in receipts if r["variant"] == variant
                                for s in r["samples"])
                result["metrics_ms"][q][variant][metric] = dict(
                    count=len(values), p50=statistics.median(values),
                    p95_nearest_rank=values[math.ceil(.95 * len(values)) - 1])
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("receipts", nargs=4, type=Path)
    parser.add_argument("--baseline-sha", required=True)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--output", required=True, type=Path)
    opt = parser.parse_args()
    result = summarize([json.loads(path.read_text()) for path in opt.receipts],
                       opt.baseline_sha, opt.candidate_sha)
    opt.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result["metrics_ms"]))
