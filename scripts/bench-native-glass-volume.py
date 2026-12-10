#!/usr/bin/env python3
"""Diagnostic only: same-host CPU submission time, not GPU or input latency."""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys


def instrument(root):
    path = root / "src/backend/x11/compositor/render.rs"
    source = path.read_text()
    old = 'cpu_ms={}",self.frame_stats.frame_count,overlay.title.contains("THEME"),self.sysui_text_dirty,self.needs_render,self.system_ui_island.size(),trace_start.map_or(0,|start|start.elapsed().as_millis())'
    new = old.replace("cpu_ms", "cpu_us").replace("as_millis", "as_micros")
    assert source.count(old) == 1
    path.write_text(source.replace(old, new))


def samples(root, original, candidate, out):
    source = root / "scripts/test-appearance-settings.py"
    fixture = source.with_name(".bench-native-glass-volume-private.py")
    anchor = '            pointer(released, 0.48, "click", "2")'
    text = source.read_text()
    # The card springs horizontally while the first grip is painted. Re-read
    # the latest geometry after a settled capture and keep the chosen targets
    # in the receipt rather than widening the audio-value tolerance.
    for shot, refresh in (
        ("volume-glass-idle",
         'initial = wait(lambda: current_grip(opening, False, 0), "settled initial grip")'),
        ("volume-glass-held",
         'held = wait(lambda: current_grip(0, True), "settled held grip")'),
        ("volume-glass-released",
         'released = wait(lambda: current_grip(0, False, applied["level"]), "settled released grip")'),
    ):
        capture = f'            capture("{shot}")\n'
        assert text.count(capture) == 1
        target = {"volume-glass-idle": "initial", "volume-glass-held": "held",
                  "volume-glass-released": "released"}[shot]
        text = text.replace(capture, capture + f"            {refresh}\n"
                            + f'            report["benchmark_{target}"] = {target}\n')
    assert text.count(anchor) == 1
    fixture.write_text(text.replace(anchor, "            if os.environ.get(\"JWM_VOLUME_FRAME_PROBE\") == \"1\":\n                fixture.command(path, \"set_config\", {\"key\": \"animation.enabled\", \"value\": False})\n                time.sleep(.6)\n                samples = []\n                frame_line = re.compile(r\"draw_end frame=(\\d+) .* cpu_us=(\\d+)\")\n                wanted_level = released[\"level\"]\n                x = round(released[\"track_x\"] - 14)\n                y = round(released[\"row_y\"] + released[\"row_h\"] * 0.5)\n                for index in range(40):\n                    offset = render_trace.stat().st_size\n                    subprocess.run([\"xdotool\", \"mousemove\", str(x),\n                                    str(y + (18 if index % 2 else 0))],\n                                   env=env, check=True, timeout=5)\n                    def matching_frame():\n                        with render_trace.open() as log:\n                            log.seek(offset)\n                            lines = log.read()\n                        for match in frame_line.finditer(lines):\n                            frame, cpu_us = map(int, match.groups())\n                            raw = lines[:match.start()]\n                            begin = list(re.finditer(\n                                rf\"draw_begin frame={frame} .* dirty=(true|false) \", raw))\n                            if not begin:\n                                continue\n                            # Only count a grip from this draw, and keep\n                            # text-rebuild and warm-cache frames separate.\n                            body = raw[begin[-1].end():]\n                            if re.search(r\"volume_grip .* level=\" + str(wanted_level) +\n                                         r\" pressed=false\", body):\n                                return frame, cpu_us, begin[-1][1] == \"true\"\n                        return None\n                    frame, cpu_us, dirty = wait(matching_frame, \"warm native hover frame\", timeout=4)\n                    samples.append({\"frame\": frame, \"cpu_us\": cpu_us, \"text_rebuild\": dirty,\n                                    \"warmup\": index < 8})\n                    time.sleep(.03)\n                assert len({x[\"frame\"] for x in samples}) == len(samples), samples\n                assert audio_state() == applied, \"benchmark should not write sound\"\n                report.update(status=\"native_volume_frame_sample\", frames=samples,\n                              physical_display=False, level=wanted_level)\n                return\n\n" + anchor))
    arms = {"A": (original, "base"), "B": (candidate, "rail")}
    sequence = os.environ.get("JWM_VOLUME_SAMPLE_ORDER", "ABBA")
    assert sequence in ("ABBA", "BAAB"), sequence
    order = [arms[name] for name in sequence]
    batches = []
    try:
        for i, (binpath, label) in enumerate(order):
            run = out / f"{i}-{label}"
            flags = ["--require-volume-rail-pixels"] if label == "rail" else []
            subprocess.run([sys.executable, str(fixture), "--jwm", str(binpath),
                            "--probe-volume-grip", *flags, "--evidence-dir", str(run)],
                           env=dict(os.environ, JWM_VOLUME_FRAME_PROBE="1"), timeout=150, check=True)
            receipt = json.loads((run / "result.json").read_text())
            assert receipt["status"] == "native_volume_frame_sample" and receipt["level"] == 72
            values = [x["cpu_us"] for x in receipt["frames"] if not x["warmup"]]
            assert len(values) == 32 and min(values) > 0, values
            cached = [x["cpu_us"] for x in receipt["frames"]
                      if not x["warmup"] and not x["text_rebuild"]]
            batches.append({"arm": label, "values_us": values, "cached_us": cached})
        def stats(values):
            ordered = sorted(values)
            if not ordered:
                return {"count": 0}
            return {"count": len(values), "median_us": statistics.median(values),
                    "p95_us": ordered[(95 * len(ordered) + 99) // 100 - 1]}
        summary = {name: stats([v for run in batches if run["arm"] == name
                                for v in run["values_us"]]) for name in ("base", "rail")}
        cached = {name: stats([v for run in batches if run["arm"] == name
                               for v in run["cached_us"]]) for name in ("base", "rail")}
        result = {"sequence": sequence, "sessions": batches, "all": summary, "cached": cached}
        (out / "comparison.json").write_text(json.dumps(result, indent=2) + "\n")
        print(result["sequence"], "all", summary, "cached", cached)
    finally:
        fixture.unlink(missing_ok=True)


if __name__ == "__main__":
    if sys.argv[1] == "instrument":
        for checkout in sys.argv[2:]:
            instrument(Path(checkout))
    else:
        assert sys.argv[1] == "samples"
        samples(*map(Path, sys.argv[2:]))
