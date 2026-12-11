#!/usr/bin/env python3
"""Settled-frame difference-in-differences for the private VKMS lens twin."""
import json
from pathlib import Path
import sys
from PIL import Image, ImageChops

root = Path(sys.argv[1])
arms = ("baseline", "candidate")
themes = ("glass", "glass-dark", "paper")
evidence = {a: json.loads((root / a / "glass/volume.json").read_text()) for a in arms}
assert all((root / a / "status.txt").read_text().strip() == "0" for a in arms), evidence
assert all(evidence[a]["fixture_state_unchanged"] for a in arms)
report = {}

def open_frame(arm, theme, phase, sample):
    with Image.open(root / arm / "glass" / f"motion-{theme}-phase-{phase}-sample-{sample}.png") as png:
        return png.convert("RGB")

for theme in themes:
    geom_theme = theme if theme != "paper" else "glass"
    x, y, width = evidence["candidate"]["motion_volume_blue"][geom_theme]
    bx, by, bw = evidence["baseline"]["motion_volume_blue"][geom_theme]
    assert (x, width) == (bx, bw) and abs(y - by) <= 1 and width >= 110
    # Fallback guard box follows the OCR/blue-track receipt, rather than a
    # hand-picked image. A few pixels pad the possible thumb antialias fringe.
    roi = (x + width - 19, y - 12, x + width + 20, y + 15)
    x0, y0, x1, y1 = roi
    frames = {(a, p, n): open_frame(a, theme, p, n)
              for a in arms for p in (0, 1) for n in (0, 1)}
    def differences(left, right, threshold):
        diff = ImageChops.difference(frames[left], frames[right])
        inner = sum(sum(rgb) > threshold for rgb in diff.crop(roi).getdata())
        # First 64 rows are excluded from strict equality because the system
        # clock/status can legitimately change between independent sessions.
        # Record that area's raw drift separately, never wave it into a pass.
        lower = sum(sum(rgb) > threshold for rgb in diff.crop((0, 64, 1024, 768)).getdata())
        top = sum(sum(rgb) > threshold for rgb in diff.crop((0, 0, 1024, 64)).getdata())
        return dict(thumb_roi=inner, outside_thumb_below_top64=lower - inner, top64=top)
    noise = [differences((a, p, 0), (a, p, 1), 12) for a in arms for p in (0, 1)]
    paired = [differences(("baseline", p, n), ("candidate", p, n), 12)
              for p in (0, 1) for n in (0, 1)]
    motion = [differences((a, 0, n), (a, 1, n), 12) for a in arms for n in (0, 1)]
    def delta_at(p0, p1):
        # Work with signed changes across phases. Absolute deltas can make
        # left- and right-shifting stripes look spuriously equivalent.
        cropped = [frames[key].crop(roi).getdata() for key in
                   (("baseline", 0, p0), ("baseline", 1, p1),
                    ("candidate", 0, p0), ("candidate", 1, p1))]
        return sum(sum(abs((b1-b0)-(c1-c0)) for b0, b1, c0, c1 in zip(*row, strict=True)) > 12
                   for row in zip(*cropped, strict=True))
    treatment = [delta_at(0, 0), delta_at(1, 1)]
    report[theme] = dict(thumb_roi=roi, no_change_noise=noise, same_phase_paired=paired,
                         moving_backdrop=motion, spatial_phase_response=treatment)
    print(theme, json.dumps(report[theme]), flush=True)
    (root / "motion-comparison.json").write_text(json.dumps(report, indent=2) + "\n")
    assert min(m["outside_thumb_below_top64"] for m in motion) >= 1000, report[theme]
    assert max(p["outside_thumb_below_top64"] for p in paired) <= (
        max(r["outside_thumb_below_top64"] for r in noise) + 20), report[theme]
    local_noise = max(r["thumb_roi"] for r in noise)
    if theme == "paper":
        assert max(treatment) <= 2 * local_noise + 4, report[theme]
        assert max(p["thumb_roi"] for p in paired) <= local_noise + 4, report[theme]
    else:
        assert min(treatment) >= 2 * local_noise + 5, report[theme]
