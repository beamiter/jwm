#!/usr/bin/env python3
"""Replay the X11 same-panel continuation evidence (not a timing benchmark)."""
import collections
import hashlib
import json
from pathlib import Path
import sys

def digest(data):
    return hashlib.sha256(data).hexdigest()

def sha(path):
    return digest(path.read_bytes())

def obj(path):
    return json.loads(path.read_text(encoding="utf-8"))

def rows(path):
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

def audit(root):
    checkout = (root / "checkout.txt").read_text().splitlines()
    assert checkout == [
        "d37cb423fb1903cdec10dd731489e750ae0cc874",
        "4345d9dbdb978583365cb26b9f160376b64a94c9",
    ]
    manifest_path, = root.glob("b/corpora/*/manifest.json")
    manifest = obj(manifest_path)
    targets = manifest["target_paths"]
    assert manifest["file_count"] == 10000 and len(targets) == 2
    cohort, = root.glob("b/*-jwm-files-*")
    scope = Path(obj(cohort / "worker-config.json")["scope_root"])
    trials = rows(cohort / "trials.jsonl")
    raw = rows(cohort / "viewer-events.jsonl")
    assert len(trials) == 4 and len(raw) == 8
    start_counts = collections.Counter()
    observed = []
    for i, trial in enumerate(trials):
        assert trial["outcome"] == "observed" and trial["post_validation_stage"] == "completed"
        assert trial["manifest_sha256"] == sha(manifest_path) and trial["actions"] == 5
        name = trial["trial"]
        trace = cohort / trial["receipt"]
        assert sha(trace) == trial["receipt_sha256"]
        events = obj(trace)["events"]
        proof, = (e for e in events if e["event"] == "native-same-panel-second-open")
        first, second = proof["first_target"], proof["second_target"]
        assert first == trial["expected_target"] and {first, second} == set(targets)
        assert proof["original_query"] == manifest["query"] and proof["outside_task_clock"]
        actions = [e for e in events if e["event"] == "xtest-action"]
        assert [e["ordinal"] for e in actions] == list(range(1, 9))
        assert proof["continuation_actions"] == 3
        assert [e["argv"][-1] for e in actions[-3:]] == ["ctrl+w", "1", "Return"]
        rec = [proof["first_receipt"], proof["second_receipt"]]
        assert rec == raw[2*i:2*i+2] and rec[0]["pid"] != rec[1]["pid"]
        for stage, identity in (
            ("first-and-both", "panel"),
            ("opened", "first_window"),
            ("continuation-selected", "panel"),
            ("continuation-opened", "second_window"),
        ):
            capture, = (e for e in events if e["event"] == "evidence-capture"
                        and e["tree"] == f"{name}-{stage}.a11y.json")
            assert sha(cohort / capture["tree"]) == capture["tree_sha256"]
            assert sha(cohort / capture["screenshot"]) == capture["screenshot_sha256"]
            tree = obj(cohort / capture["tree"])
            assert tree["window"] == proof[identity]
            if stage.endswith("opened"):
                shown = targets[second if stage.startswith("continuation") else first]["content"].strip()
                assert any(n["showing"] and shown in (n["name"].strip(), n["text"].strip())
                           for n in tree["nodes"])
            if stage == "continuation-selected":
                assert any(n["showing"] and n["selected"] for n in tree["nodes"])
                assert any(n["editable"] and n["text"] == manifest["query"] for n in tree["nodes"])
        for path, receipt in zip((first, second), rec, strict=True):
            truth = targets[path]
            assert Path(receipt["opened_path"]) == scope / path
            body = receipt["opened_content"].encode()
            assert receipt["opened_content"] == truth["content"]
            assert receipt["opened_sha256"] == truth["sha256"] == digest(body)
            assert receipt["opened_bytes"] == len(body)
            assert receipt["paint_boundary"] == "gdk-frame-clock-after-paint"
            assert receipt["read_started_ns"] < receipt["after_paint_monotonic_ns"]
        assert rec[0]["after_paint_monotonic_ns"] < proof["continuation_started_ns"] < rec[1]["read_started_ns"]
        start_counts[first] += 1
        observed.append({"trial": name, "first": first, "second": second,
                         "same_search_window": True, "gestures_after_first_open": 3,
                         "opened_sha256": [r["opened_sha256"] for r in rec]})
    assert start_counts == dict.fromkeys(targets, 2)
    return {"first_searches": len(trials), "verified_opens": len(raw),
            "binary_sha256": (root / "binary.sha256").read_text().split()[0],
            "explicit_focus_transition_not_counted_as_gesture": True,
            "observations": observed}

if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("audit must be run with assertions enabled")
    print(json.dumps(audit(Path(sys.argv[1])), indent=2, ensure_ascii=False))
