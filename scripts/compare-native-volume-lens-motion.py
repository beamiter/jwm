#!/usr/bin/env python3
"""Settled-frame difference-in-differences for the private VKMS lens twin."""
import json
from pathlib import Path
import sys
from PIL import Image, ImageChops

root = Path(sys.argv[1])
arms = ("baseline", "candidate")
themes = ("glass", "glass-dark", "paper", "reduced-glass-dark")
status = {a: (root / a / "status.txt").read_text().strip() for a in arms}
assert all(code == "0" for code in status.values()), status
evidence = {a: json.loads((root / a / "glass/volume.json").read_text()) for a in arms}
assert all(evidence[a]["fixture_state_unchanged"] for a in arms)
report = {}

def open_frame(arm, theme, phase, sample):
    with Image.open(root / arm / "glass" / f"motion-{theme}-phase-{phase}-sample-{sample}.png") as png:
        return png.convert("RGB")

for theme in themes:
    geom_theme = theme if theme != "paper" else "glass"
    x, y, width = evidence["candidate"]["motion_volume_blue"][geom_theme]
    bx, by, bw = evidence["baseline"]["motion_volume_blue"][geom_theme]
    assert x == bx and abs(y - by) <= 1 and min(width, bw) >= 110
    assert abs(width - bw) <= (2 if theme == 'glass-dark' else 0), (theme, width, bw)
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
    # The red/cyan phase stamp is at the left edge. This witness cannot
    # pass merely because the stamp changed with an otherwise static scene.
    unmarked_strip = (90, 140, 210, 650)
    stripe_witness = [
        sum(sum(rgb) > 12 for rgb in ImageChops.difference(frames[a, 0, n], frames[a, 1, n])
            .crop(unmarked_strip).getdata())
        for a in arms for n in (0, 1)
    ]
    def delta_at(p0, p1):
        # Compare signed phase changes. Absolute deltas can make opposite
        # stripe displacements look equivalent. Retain quantization details.
        cropped = [frames[key].crop(roi).getdata() for key in
                   (("baseline", 0, p0), ("baseline", 1, p1),
                    ("candidate", 0, p0), ("candidate", 1, p1))]
        return [sum(abs((b1-b0)-(c1-c0)) for b0, b1, c0, c1 in zip(*row, strict=True))
                for row in zip(*cropped, strict=True)]
    values = [delta_at(0, 0), delta_at(1, 1)]
    local_noise = max(differences((a, p, 0), (a, p, 1), 1)["thumb_roi"]
                      for a in arms for p in (0, 1))
    sensitive = [sum(p > 1 for p in sample) for sample in values]
    strong = [sum(p > 12 for p in sample) for sample in values]
    repeat_bound = 2 * local_noise + 4
    report[theme] = dict(
        thumb_roi=roi, no_change_noise=noise, same_phase_paired=paired,
        moving_backdrop=motion, stripe_witness_no_marker=stripe_witness,
        response_pixels_above_1=sensitive, response_pixels_above_12=strong,
        max_summed_rgb_difference=[max(a) for a in values],
        local_repeat_noise_above_1=local_noise,
        detectable_above_repeat_noise=min(sensitive) > repeat_bound,
        strong_response_above_preflight_threshold=min(strong) >= 2 *
        max(r["thumb_roi"] for r in noise) + 5,
    )
    if theme == "glass-dark":
        # Center from the old-blue span; the antialiased raw thumb may
        # move one color-threshold pixel without moving the rail.
        cx, cy = bx + bw + 7, by + 2
        def luma(rgb):
            def decode(v):
                v = v / 255
                return v / 12.92 if v <= .04045 else ((v + .055) / 1.055) ** 2.4
            return sum(w * decode(v) for w, v in zip((.2126,.7152,.0722), rgb, strict=True))
        def compare_contrast(image):
            def sample(points, fraction):
                values = sorted(luma(image.getpixel(point)) for point in points)
                return values[min(len(values)-1, int(fraction * len(values)))]
            dark_track = sample(((a,b) for a in range(cx+10,cx+17)
                                 for b in range(cy-1,cy+2)), .5)
            center = sample(((a,b) for a in range(cx-2,cx+3) for b in range(cy-1,cy+2)), .5)
            rim = sample(((a,b) for a in range(cx-7,cx+8) for b in range(cy-7,cy+8)
                          if 5.3 < ((a-cx)**2+(b-cy)**2)**.5 < 7.3), .75)
            return [(max(value,dark_track)+.05)/(min(value,dark_track)+.05) for value in (center,rim)]
        results = []
        for phase in (0, 1):
            for sample_index in (0, 1):
                prior, after = [compare_contrast(frames[arm, phase, sample_index]) for arm in arms]
                results.append(dict(phase=phase, sample=sample_index, stock=prior, candidate=after))
        report[theme]["sampled_face_perimeter_contrast"] = results
        (root / "motion-comparison.json").write_text(json.dumps(report, indent=2)+"\n")
        assert all(r["candidate"][1] >= r["stock"][1] + .10
                   and r["candidate"][0] >= r["stock"][0] - .05 for r in results), results
    print(theme, json.dumps(report[theme]), flush=True)
    (root / "motion-comparison.json").write_text(json.dumps(report, indent=2) + "\n")
    assert min(stripe_witness) >= 1000, report[theme]
    assert max(p["outside_thumb_below_top64"] for p in paired) <= (
        max(r["outside_thumb_below_top64"] for r in noise) + 20), report[theme]
    if theme != "glass-dark":
        assert max(sensitive) <= repeat_bound, report[theme]
        assert max(p["thumb_roi"] for p in paired) <= max(r["thumb_roi"] for r in noise) + 4, report[theme]
    else:
        assert report[theme]["strong_response_above_preflight_threshold"], report[theme]
