#!/usr/bin/env python3
"""Read-only audit of native flow; leaves the downloaded evidence unchanged."""
from collections import Counter
from pathlib import Path
import hashlib
import json
import struct
import sys

ROOT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(__file__).parent / "evidence"
APP_IDS = {"JWM Files": "jwm-files", "Nemo": "nemo", "Nautilus": "nautilus"}


def read(path):
    return json.loads(path.read_text())


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def point_inside(box, point):
    return box[0] <= point[0] < box[0] + box[2] and box[1] <= point[1] < box[1] + box[3]


def box_inside(outer, inner):
    return (outer[0] <= inner[0] and outer[1] <= inner[1]
            and inner[0] + inner[2] <= outer[0] + outer[2]
            and inner[1] + inner[3] <= outer[1] + outer[3])


def text(node):
    return "\n".join(str(node.get(key, "")) for key in ("name", "text", "description"))


def one(events, kind):
    found = [event for event in events if event["event"] == kind]
    assert len(found) == 1, (kind, len(found))
    return found[0]


report = {
    "schema": "jwm-native-full-flow-audit-1",
    "workflow_run": 46799208311,
    "source_commit": "cb251428cd2c97a6883687f5845ec524307cc91c",
    "raw_evidence_unchanged": True,
    "scope": "Formal native traces only; separate warmups checked for reuse, pilot excluded",
    "limits": "Coordinate and time consistency audit; independent pixel and semantic audits are separate",
    "states": [], "observations": [], "layout_waits": [], "unsupported": [], "errors": [],
}

for rp in sorted(ROOT.glob("[0-9][0-9]-*/trials.jsonl")):
    state = rp.parent
    rows = lines(rp)
    marker = read(state / "native-completion.json")
    config = read(state / "worker-config.json")
    state_record = {"state": state.name, "outcomes": dict(Counter(r["outcome"] for r in rows)),
                    "target_counts": dict(Counter(r.get("expected_target") for r in rows if r["outcome"] == "observed")),
                    "actions": dict(Counter(str(r.get("actions")) for r in rows if r["outcome"] == "observed")),
                    "completion_marker": marker, "completion_marker_sha256": sha(state / "native-completion.json")}
    report["states"].append(state_record)
    try:
        assert marker["schema"] == "jwm-search-native-completion-1"
        assert marker["app"] == config["app"] and marker["surface"] == config["surface"]
        assert marker["run_id"] == config["metadata"]["run_id"]
        assert marker["outside_task_clock"] is True
        assert marker["returncode"] == (1 if all(r["outcome"] == "unsupported" for r in rows) else 0)
    except Exception as error:
        report["errors"].append({"state": state.name, "check": "completion marker", "error": repr(error)})
    if all(r["outcome"] == "unsupported" for r in rows):
        for r in rows:
            try:
                assert r["app"] == "JWM Files" and r["surface"] == "reused"
                assert sha(state / r["receipt"]) == r["receipt_sha256"]
                evidence = r["capability_evidence"]
                assert evidence["kind"] == "source-contract" and evidence["runtime_observation_claimed"] is False
                report["unsupported"].append({"state": state.name, "reason": r["reason"], "capability_evidence": evidence})
            except Exception as error:
                report["errors"].append({"state": state.name, "check": "unsupported contract", "error": repr(error)})
        continue
    try:
        assert len(rows) == 30 and all(r["outcome"] == "observed" for r in rows)
        assert sorted(Counter(r["expected_target"] for r in rows).values()) == [15, 15]
        assert ["beta" if index % 2 == 0 else "alpha" for index in range(30)] == [r["expected_target"].split("/")[1] for r in rows]
    except Exception as error:
        report["errors"].append({"state": state.name, "check": "formal sample balance", "error": repr(error)})
    raw_viewer = lines(state / "viewer-events.jsonl")
    warmup = None
    fresh_pids = []
    if rows[0]["surface"] == "reused":
        try:
            warmups = lines(state / "warmups.jsonl")
            assert len(warmups) == 1 and warmups[0]["outcome"] == "observed"
            warm_trace = read(state / warmups[0]["receipt"])
            warmup = one(warm_trace["events"], "application-ready")
            warm_start = one(warm_trace["events"], "search-invoked")["monotonic_start_ns"]
            warm_resizes = [event for event in warm_trace["events"]
                            if event["event"] == "xtest-action" and "resize" in event["action"]]
            assert all(event["monotonic_ns"] < warm_start for event in warm_resizes)
            state_record["warmup"] = {"trial": warmups[0]["trial"], "receipt_sha256": warmups[0]["receipt_sha256"],
                                      "window": warmup["window"], "pid": warmup["pid"], "excluded_from_formal": True,
                                      "name_column_resizes_before_warmup_task": len(warm_resizes)}
        except Exception as error:
            report["errors"].append({"state": state.name, "check": "separate warmup", "error": repr(error)})
    for r in rows:
        trial_record = {"state": state.name, "trial": r["trial"], "target": r.get("expected_target"),
                        "receipt_sha256": r["receipt_sha256"]}
        try:
            tp = state / r["receipt"]
            assert sha(tp) == r["receipt_sha256"]
            t = read(tp)
            events = t["events"]
            assert r["timing_method"] == t["timing_method"] == "xtest-to-atspi-visible-and-x11-capture-v3"
            assert r["opened_path"] == r["expected_target"]
            start = one(events, "search-invoked")["monotonic_start_ns"]
            basis = one(events, "result-selection-basis")
            bt = basis["observed_tree"]
            geometry = basis["result_geometry"]
            trial_record["window_dimensions"] = {"search": bt["coordinate_context"]["x11_geometry"],
                                                   "framebuffer": bt["coordinate_context"]["screen_bounds"]}
            assert len(geometry) == 2 and set(g["path"] for g in geometry) == set(r["result_paths"])
            for g in geometry:
                click_bounds = bt["nodes"][g["click_node_id"]]["bounds"]
                assert click_bounds == g["click_bounds"] and click_bounds[2] > 4 and click_bounds[3] > 4
                assert box_inside(bt["coordinate_context"]["screen_bounds"], g["row_bounds"])
                allocated = []
                for pn in g["path_nodes"]:
                    node = bt["nodes"][pn["id"]]
                    bounds = node["bounds"]
                    assert bounds == pn["bounds"] and g["path_source"] in text(node)
                    if bounds[2] > 4 and bounds[3] > 4 and box_inside(g["row_bounds"], bounds):
                        allocated.append(pn["id"])
                assert allocated
            action = next(e for e in events if e["event"] == "xtest-action"
                          and e["action"] == "select the instructed duplicate by its visible path")
            assert action["argv"][0] == "mousemove" and action["argv"][3:] == ["click", "1"]
            point = list(map(int, action["argv"][1:3]))
            hits = [g["path"] for g in geometry if point_inside(g["row_bounds"], point)]
            assert hits == [r["expected_target"]]
            hit = one(events, "result-selection-hit-tested")
            assert hit["point"] == point and hit["result_path"] == r["expected_target"]
            assert bt["monotonic_ns"] <= basis["monotonic_ns"] <= hit["monotonic_ns"] <= action["monotonic_ns"]
            captures = [e for e in events if e["event"] == "evidence-capture"]
            first = next(e for e in captures if "-first." in e["tree"] or "-first-and-both." in e["tree"])
            both = next(e for e in captures if "-both." in e["tree"] or "-first-and-both." in e["tree"])
            opened = next(e for e in captures if "-opened." in e["tree"])
            assert both["captured_monotonic_ns"] <= action["monotonic_ns"]
            for field, capture in [("first_correct_ms", first), ("both_correct_ms", both), ("verified_open_ms", opened)]:
                assert abs(r[field] - (capture["captured_monotonic_ns"] - start) / 1e6) < 1e-8
            for capture in captures:
                assert sha(state / capture["tree"]) == capture["tree_sha256"]
                assert sha(state / capture["screenshot"]) == capture["screenshot_sha256"]
                dimensions = struct.unpack(">II", (state / capture["screenshot"]).read_bytes()[16:24])
                assert dimensions == (capture["width"], capture["height"])
                assert capture["artifact_write_started_ns"] >= opened["captured_monotonic_ns"]
                assert abs(capture["artifact_write_ms"] - (capture["artifact_write_finished_ns"] - capture["artifact_write_started_ns"]) / 1e6) < 1e-8
            v = one(events, "viewer-observation")["receipt"]
            assert v in raw_viewer
            assert v["paint_boundary"] == "gdk-frame-clock-after-paint"
            assert v["read_started_ns"] <= v["after_paint_monotonic_ns"] <= v["monotonic_ns"] <= opened["captured_monotonic_ns"]
            assert hashlib.sha256(v["opened_content"].encode()).hexdigest() == v["opened_sha256"] == r["opened_sha256"]
            assert v["opened_path"].endswith("/search-root/" + r["opened_path"])
            actions = [e for e in events if e["event"] == "xtest-action" and start <= e["monotonic_ns"] <= opened["captured_monotonic_ns"]]
            assert len(actions) == r["actions"]
            completion = one(events, "native-search-complete")
            if r["app"] == "JWM Files":
                assert completion["monotonic_ns"] < action["monotonic_ns"]
                assert completion["evidence"]["first"] == 1 and completion["evidence"]["last"] == 2
                reveal = one(events, "native-reveal-selection")
                assert reveal["observed_relative_path"] == r["expected_target"] and reveal["search_surface_closed"] is True
                assert reveal["observed_parent_title"].endswith("/search-root/" + r["expected_target"].rsplit("/", 1)[0])
                trial_record["window_dimensions"]["main"] = reveal["observed_tree"]["coordinate_context"]["x11_geometry"]
            else:
                assert completion["monotonic_ns"] > opened["captured_monotonic_ns"] and completion["stage"] == "after-verified-open"
                post_start = one(events, "post-validation-started")
                post_end = one(events, "post-validation-finished")
                assert post_start["monotonic_ns"] > opened["captured_monotonic_ns"]
                assert post_end["stage"] == "completed" and post_end["post_validation_actions"] == 3
                assert abs(post_end["post_validation_ms"] - (post_end["monotonic_ns"] - post_start["monotonic_ns"]) / 1e6) < 1e-8
                trial_record["post_validation_actions"] = post_end["post_validation_actions"]
            resizes = [e for e in events if e["event"] == "xtest-action" and "resize" in e["action"]]
            assert all(e["monotonic_ns"] < start for e in resizes)
            trial_record["name_column_resizes_before_task"] = len(resizes)
            if r["surface"] == "fresh":
                fresh_pids.append(one(events, "application-ready")["pid"])
            else:
                assert not any(e["event"] == "application-ready" for e in events)
                reset = one(events, "reset-query-cleared-results")
                query_reset = next(e for e in events if e["event"] == "query-input-observed"
                                   and e["requested_query"] == "jwm-benchmark-absent-reset")
                query_new = next(e for e in events if e["event"] == "query-input-observed" and e["requested_query"] == r["query"])
                assert query_reset["monotonic_ns"] < reset["monotonic_ns"] < start < query_new["monotonic_ns"]
                empty = reset["native_empty_state"]
                assert empty["window"] == bt["window"] == warmup["window"]
                visible = "\n".join(text(n) for n in empty["nodes"] if n.get("showing"))
                assert "No files found" in visible or "No Results Found" in visible
                assert "机房交接.txt" not in visible
                if r["app"] == "Nautilus":
                    assert query_reset["observed_title"] == "Search for “jwm-benchmark-absent-reset”"
                    assert query_new["observed_title"] == "Search for “机房交接”"
                trial_record["reuse_reset"] = {"distinct_query_readback_ns": query_reset["monotonic_ns"],
                                               "explicit_empty_ns": reset["monotonic_ns"], "task_start_ns": start,
                                               "new_query_readback_ns": query_new["monotonic_ns"],
                                               "unchanged_window": bt["window"], "separate_warmup_pid": warmup["pid"]}
            unready = [e for e in events if e["event"] == "result-layout-not-ready"]
            if unready:
                assert max(e["monotonic_ns"] for e in unready) < both["captured_monotonic_ns"]
                report["layout_waits"].append({"state": state.name, "trial": r["trial"], "target": r["expected_target"],
                                              "receipt_sha256": r["receipt_sha256"], "unready_events": unready,
                                              "first_capture_ns": first["captured_monotonic_ns"],
                                              "both_capture_ns": both["captured_monotonic_ns"],
                                              "selection_ns": action["monotonic_ns"], "selection_point": point,
                                              "allocated_geometry": geometry})
            trial_record.update(status="passed", actual_xtest_point=point,
                                basis_equals_both_capture_tree=read(state / both["tree"]) == bt,
                                action_count=len(actions), layout_wait_events=len(unready),
                                verified_open_ms=r["verified_open_ms"])
        except Exception as error:
            trial_record.update(status="audit_error", error=repr(error))
            report["errors"].append({"state": state.name, "trial": r["trial"], "error": repr(error)})
        report["observations"].append(trial_record)
    if fresh_pids:
        state_record["distinct_fresh_processes"] = len(set(fresh_pids))
        if len(set(fresh_pids)) != len(rows):
            report["errors"].append({"state": state.name, "check": "distinct fresh processes", "pids": fresh_pids})

report["summary"] = {
    "supported_states": sum("observed" in s["outcomes"] for s in report["states"]),
    "formal_observations_audited": len(report["observations"]),
    "audit_passed": sum(r["status"] == "passed" for r in report["observations"]),
    "unsupported_states": len(report["unsupported"]),
    "reused_resets_verified": sum("reuse_reset" in r for r in report["observations"]),
    "live_layout_waits": len(report["layout_waits"]),
    "errors": len(report["errors"]),
}
out = ROOT.parent / "native-full-flow-audit.json"
out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
print(json.dumps({"report": str(out), **report["summary"], "error_details": report["errors"][:12]}, ensure_ascii=False))
raise SystemExit(bool(report["errors"]))
