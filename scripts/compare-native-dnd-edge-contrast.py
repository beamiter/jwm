#!/usr/bin/env python3
"""Measure local thumb perimeter relative to the same frame's bare track."""
import json
import math
from pathlib import Path
from statistics import median
import sys
from PIL import Image

root = Path(sys.argv[1])
arms = ("baseline", "candidate", "baseline-repeat")
themes = ("glass", "glass-dark", "glass-dark-reduced")
stats = {
    arm: json.loads((root / arm / "glass/dnd-wayland.json").read_text())
    for arm in arms
}
assert all(s["status"] == "verified" and s["themes"]["paper-reduced"]["no_glass_switch"]
           for s in stats.values())


def luminance(rgb):
    linear = [(c/255)/12.92 if c <= 10 else ((c/255+.055)/1.055)**2.4 for c in rgb]
    return sum(a*b for a, b in zip((.2126, .7152, .0722), linear))


def contrast(a, b):
    return (max(a,b)+.05)/(min(a,b)+.05)


def inspect(arm, theme, state):
    folder = root / arm / "glass"
    rect = stats[arm]["themes"][theme]["track"]
    x, y, _, _ = rect
    with Image.open(folder / f"dnd-{theme}-{state}.png") as src:
        assert src.size == (1024,768)
        pic = src.convert("RGB")
    center = x+(25.5 if state == "on" else 8.5)
    rail_sample = x+(10 if state == "on" else 23)
    reference = median(luminance(pic.getpixel((rail_sample+a, y+8+b)))
                       for a in (-1,0,1) for b in (-1,0,1))
    face, edge = [], []
    for i in range(x, x+34):
        for j in range(y, y+17):
            r = math.hypot(i+.5-center, j+.5-(y+8.5))
            lum = luminance(pic.getpixel((i,j)))
            if r <= 3.5:
                face.append(lum)
            elif 4.6 <= r <= 6.5:
                edge.append(contrast(lum, reference))
    assert len(edge) >= 55 and len(face) >= 25
    return {"track": rect, "edge_median": median(edge),
            "edge_samples": len(edge), "edge_at_least_2_2": sum(c >= 2.2 for c in edge),
            "face_span": max(face)-min(face)}


report = {}
for theme in themes:
    for state in ("off", "on"):
        values = [inspect(a, theme, state) for a in arms]
        before, change, repeat = values
        assert all(abs(coordinate - ref) <= 1 for item in values
                   for coordinate, ref in zip(item["track"], before["track"]))
        noise = abs(before["edge_at_least_2_2"]-repeat["edge_at_least_2_2"])
        gain = change["edge_at_least_2_2"] - max(before["edge_at_least_2_2"], repeat["edge_at_least_2_2"])
        report[f"{theme}-{state}"] = {"before_candidate_repeat": values, "gain": gain, "repeat_delta": noise,
                                      "visible_above_repeat": gain > max(noise, 6)}
(root / "dnd-edge-comparison.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report), flush=True)
# Require the readability improvement without unstable pixels at rest.
candidate = stats["candidate"]["themes"]
failures = {k: (candidate[k]["repeat"], candidate[k]["restored"]) for k in themes
            if max(candidate[k]["repeat"], candidate[k]["restored"]) > 4}
assert not failures, ("stationary candidate instability", failures)
assert all(row["visible_above_repeat"] for row in report.values()), report
