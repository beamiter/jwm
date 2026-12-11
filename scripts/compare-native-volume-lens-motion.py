#!/usr/bin/env python3
"""Settled-frame difference-in-differences for the private VKMS lens twin."""
import json
import re
from pathlib import Path
import sys
from PIL import Image, ImageChops

root = Path(sys.argv[1])
arms = ("baseline", "candidate")
themes = ("glass", "glass-dark", "paper")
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
    geometry = None
    if theme == "glass-dark":
        # A refracting edge can change the blue pixel count without moving
        # the control. Compare exact compositor geometry, not a color proxy.
        assert abs(width-bw) <= 1, (width, bw)
        stamps = {}
        samples = {}
        for arm in arms:
            s = (root / arm / "jwm.log").read_text()
            records = re.findall(r"NATIVE_DARK_VOLUME_GEOM stamp=(\d+) thumb=(\[[^\]]+\]) track=(\[[^\]]+\])", s)
            assert records, arm
            by_time = [(int(at), tuple(json.loads(t) for t in (thumb, track)))
                       for at, thumb, track in records]
            for phase in (0, 1):
                for repeat in (0, 1):
                    key = f"{theme}/{phase}/{repeat}"
                    captured = evidence[arm]["motion_capture_realtime_ns"][key]
                    candidates = [(at, geom) for at, geom in by_time if 0 <= captured-at <= 800_000_000]
                    assert candidates, (arm, key)
                    latest, parsed = max(candidates, key=lambda record: record[0])
                    stamps[arm, phase, repeat] = captured-latest
                    samples[arm, phase, repeat] = parsed
        geometry = samples["baseline", 1, 1]
        # Optical width jitter is permitted only if rendered geometry itself
        # has the same physical bounds and size in every captured phase.
        fingerprint = lambda geom: tuple(tuple(round(n) for n in rect) for rect in geom)
        assert all(fingerprint(v) == fingerprint(geometry) and all(
            abs(n-m) <= .25 for rect, old in zip(v, geometry, strict=True)
            for n,m in zip(rect, old, strict=True)) for v in samples.values()), samples
        (gx, gy, gw, gh), (tx, ty, tw, th) = geometry
        assert 12 <= gw <= 14 and gw == gh and tx < gx < tx+tw and 5 <= th <= 7, geometry
        roi = (int(gx)-8, int(gy)-6, int(gx+gw)+9, int(gy+gh)+7)
    else:
        assert width == bw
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
    # Sample the visible thumb and the unfilled track, using the rail
    # location inferred from OCR/track pixels. Report these as sampled
    # contrast, not a whole-control accessibility verdict.
    def luminance(rgb):
        def linear(channel):
            x = channel / 255
            return x / 12.92 if x <= 0.04045 else ((x + .055) / 1.055) ** 2.4
        return sum(linear(c) * w for c, w in zip(rgb, (.2126, .7152, .0722), strict=True))
    if theme == "glass-dark":
        c0, cy = round(gx + gw / 2), round(gy + gh / 2)
        track_start = round(gx + gw) + 3
        assert track_start + 6 < tx + tw
        samples = []
        for phase in (0, 1):
            for arm in arms:
                im = frames[arm, phase, 1]
                thumb = sorted(luminance(im.getpixel((px, py)))
                               for px in range(c0 - 2, c0 + 3) for py in range(cy - 1, cy + 2))
                track = sorted(luminance(im.getpixel((px, py)))
                               for px in range(track_start, track_start + 7) for py in range(cy - 1, cy + 2))
                lo, hi = sorted((thumb[len(thumb)//2], track[len(track)//2]))
                face = (hi+.05)/(lo+.05)
                mx, my = gx + gw / 2, gy + gh / 2
                rim = sorted(luminance(im.getpixel((px, py)))
                             for px in range(round(gx), round(gx + gw) + 1)
                             for py in range(round(gy), round(gy + gh) + 1)
                             if 5.3 < ((px - mx)**2 + (py - my)**2)**.5 < 7.3)
                rim_luma = rim[int(.75 * len(rim))]
                track_luma = track[len(track)//2]
                rim_contrast = (max(rim_luma, track_luma)+.05)/(min(rim_luma, track_luma)+.05)
                samples.append(dict(arm=arm, phase=phase, median_luma_contrast=face,
                                    high_rim_luma_contrast=rim_contrast))
        report[theme]["thumb_track_sample"] = samples
        baseline, candidate = ([s for s in samples if s["arm"] == a] for a in arms)
        delta = [r["high_rim_luma_contrast"]-l["high_rim_luma_contrast"]
                 for l,r in zip(baseline, candidate, strict=True)]
        report[theme]["rim_contrast_ratio_delta"] = delta
        report[theme]["rim_trial_meaningful"] = min(delta) >= .05
        report[theme]["settled_thumb_track_geometry"] = geometry
        report[theme]["geometry_capture_max_age_ms"] = max(stamps.values()) / 1e6
        report[theme]["paired_blue_span_widths"] = [bw, width]
    print(theme, json.dumps(report[theme]), flush=True)
    (root / "motion-comparison.json").write_text(json.dumps(report, indent=2) + "\n")
    assert min(stripe_witness) >= 1000, report[theme]
    assert max(p["outside_thumb_below_top64"] for p in paired) <= (
        max(r["outside_thumb_below_top64"] for r in noise) + 20), report[theme]
    if theme == "paper":
        assert max(sensitive) <= repeat_bound, report[theme]
        assert max(p["thumb_roi"] for p in paired) <= max(r["thumb_roi"] for r in noise) + 4, report[theme]
    # A well-calibrated optical null is meaningful evidence, not a harness
    # failure or a pass of the strong-response criterion.
