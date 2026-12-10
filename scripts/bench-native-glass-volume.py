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
    assert text.count(anchor) == 1
    fixture.write_text(text.replace(anchor, "            if os.environ.get(\"JWM_VOLUME_FRAME_PROBE\") == \"1\":\n                fixture.command(path, \"set_config\", {\"key\": \"animation.enabled\", \"value\": False})\n                time.sleep(.6)\n                samples = []\n                frame_line = re.compile(r\"draw_end frame=(\\d+) .* cpu_us=(\\d+)\")\n                wanted_level = released[\"level\"]\n                x = round(released[\"track_x\"] - 14)\n                y = round(released[\"row_y\"] + released[\"row_h\"] * 0.5)\n                for index in range(40):\n                    offset = render_trace.stat().st_size\n                    subprocess.run([\"xdotool\", \"mousemove\", str(x),\n                                    str(y + (18 if index % 2 else 0))],\n                                   env=env, check=True, timeout=5)\n                    def matching_frame():\n                        with render_trace.open() as log:\n                            log.seek(offset)\n                            lines = log.read()\n                        for match in frame_line.finditer(lines):\n                            # A successful frame must draw the live 72%\n                            # volume row, not an opening/closing trace.\n                            if re.search(r\"volume_grip .* level=\" + str(wanted_level) +\n                                         r\" pressed=false\", lines[:match.start()]):\n                                return tuple(map(int, match.groups()))\n                        return None\n                    frame, cpu_us = wait(matching_frame, \"warm native hover frame\", timeout=4)\n                    samples.append({\"frame\": frame, \"cpu_us\": cpu_us,\n                                    \"warmup\": index < 8})\n                    time.sleep(.03)\n                assert len({x[\"frame\"] for x in samples}) == len(samples), samples\n                assert audio_state() == applied, \"benchmark should not write sound\"\n                report.update(status=\"native_volume_frame_sample\", frames=samples,\n                              physical_display=False, level=wanted_level)\n                return\n\n" + anchor))
    order = [(original, "base"), (candidate, "rail"), (candidate, "rail"), (original, "base")]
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
            batches.append({"arm": label, "values_us": values})
        def stats(values):
            ordered = sorted(values)
            return {"count": len(values), "median_us": statistics.median(values),
                    "p95_us": ordered[(95 * len(ordered) + 99) // 100 - 1]}
        summary = {name: stats([v for run in batches if run["arm"] == name
                                for v in run["values_us"]]) for name in ("base", "rail")}
        (out / "comparison.json").write_text(json.dumps({"order": batches, "summary": summary},
                                                         indent=2) + "\n")
        print(summary)
    finally:
        fixture.unlink(missing_ok=True)


if __name__ == "__main__":
    if sys.argv[1] == "instrument":
        for checkout in sys.argv[2:]:
            instrument(Path(checkout))
    else:
        assert sys.argv[1] == "samples"
        samples(*map(Path, sys.argv[2:]))
