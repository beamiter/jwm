#!/usr/bin/env python3
"""Interleaved same-runner panel CPU submission probe; not GPU/input latency."""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys

SAMPLE = '''
            if os.environ.get("JWM_DUAL_FRAME_PROBE") == "1":
                fixture.command(path, "set_config", {"key": "animation.enabled", "value": False})
                time.sleep(.7)
                bright_rect = bounds(80, False)
                assert bright_rect
                x = round(bright_rect[0] - 18)
                ys = [round(row[2] + row[3] * .5) for row in
                      (volume_rect, bright_rect)]
                frame_samples = []
                frame_end = re.compile(r"draw_end frame=(\\d+) .* cpu_us=(\\d+)")
                for index in range(32):
                    offset = trace.stat().st_size
                    subprocess.run(["xdotool", "mousemove", str(x), str(ys[index % 2])],
                                   env=env, check=True, timeout=5)

                    def sample_frame():
                        with trace.open() as log:
                            log.seek(offset)
                            chunk = log.read()
                        for match in frame_end.finditer(chunk):
                            frame, uses = map(int, match.groups())
                            before = chunk[:match.start()]
                            starts = list(re.finditer(
                                rf"draw_begin frame={frame} .* dirty=(true|false) ", before))
                            if not starts:
                                continue
                            recent = before[starts[-1].end():]
                            if (re.search(r"brightness_track .* level=80 pressed=false", recent)
                                    and re.search(r"volume_grip .* level=35 pressed=false", recent)):
                                return frame, uses, starts[-1][1] == "true"
                        return None

                    frame, micros, dirty = wait(sample_frame, "both-slider warm panel frame", timeout=4)
                    frame_samples.append({"frame": frame, "cpu_us": micros,
                                          "text_rebuild": dirty, "warmup": index < 8})
                    time.sleep(.03)
                assert len({item["frame"] for item in frame_samples}) == len(frame_samples)
                assert brightness_state() == before_release and audio_state() == initial_audio
                report.update(status="native_dual_frame_sample", frames=frame_samples,
                              physical_backlight=False, screen_layout="two_live_slider_rows")
                return
'''


def instrument(root):
    path = root / "src/backend/x11/compositor/render.rs"
    source = path.read_text()
    old = 'cpu_ms={}",self.frame_stats.frame_count,overlay.title.contains("THEME"),self.sysui_text_dirty,self.needs_render,self.system_ui_island.size(),trace_start.map_or(0,|start|start.elapsed().as_millis())'
    new = old.replace("cpu_ms", "cpu_us").replace("as_millis", "as_micros")
    assert source.count(old) == 1
    path.write_text(source.replace(old, new))


def summarize(values):
    ordered = sorted(values)
    if not values:
        return {"count": 0}
    return {"count": len(values), "p50_us": statistics.median(values),
            "p95_us": ordered[(95 * len(ordered) + 99) // 100 - 1]}


def compare(root, base, render, out):
    fixture = root / "scripts/.bench-private-dual-glass.py"
    original = (root / "scripts/test-appearance-settings.py").read_text()
    anchor = '            capture("brightness-x11-released")'
    assert original.count(anchor) == 1
    fixture.write_text(original.replace(anchor, SAMPLE + "\n" + anchor))
    bins = {"A": base, "B": render}
    labels = {"A": "legacy_brightness", "B": "rounded_brightness"}
    sequence = os.environ.get("JWM_DUAL_FRAME_ORDER", "ABBA")
    assert sequence in ("ABBA", "BAAB"), sequence
    sessions = []
    try:
        for index, arm in enumerate(sequence):
            report = out / f"{index}-{labels[arm]}"
            subprocess.run([sys.executable, str(fixture), "--jwm", str(bins[arm]),
                            "--probe-brightness", "--evidence-dir", str(report)],
                           env=dict(os.environ, JWM_DUAL_FRAME_PROBE="1"), timeout=140, check=True)
            received = json.loads((report / "result.json").read_text())
            assert received["status"] == "native_dual_frame_sample", received
            frames = [item for item in received["frames"] if not item["warmup"]]
            assert len(frames) == 24 and min(r["cpu_us"] for r in frames) > 0
            sessions.append({"arm": labels[arm], "frames": frames})
        totals = {}
        for label in labels.values():
            frames = [frame for s in sessions if s["arm"] == label for frame in s["frames"]]
            totals[label] = {"all": summarize([item["cpu_us"] for item in frames]),
                             "cached": summarize([item["cpu_us"] for item in frames if not item["text_rebuild"]])}
        result = {"scope": "X11_cpu_submission_only", "sequence": sequence,
                  "sessions": sessions, "summary": totals}
        (out / "comparison.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps({"sequence": sequence, "summary": totals}))
    finally:
        fixture.unlink(missing_ok=True)


if __name__ == "__main__":
    if sys.argv[1] == "instrument":
        for checkout in sys.argv[2:]:
            instrument(Path(checkout))
    else:
        assert sys.argv[1] == "compare"
        compare(*map(Path, sys.argv[2:]))
