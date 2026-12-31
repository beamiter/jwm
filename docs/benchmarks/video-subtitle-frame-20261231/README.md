# Video subtitle: separate seek, sink and presentation evidence

At exact edc0ae0133d6b4202b477cc6d4c0f78cab64261a the
[Native GTK job](https://github.com/beamiter/jwm/actions/runs/52961011992/job/163973578684)
built Video and passed the MPRIS identity tests, including real repeated
Metadata across focus/reopen. The independent subtitle pixel step failed
at the first plain seek, before loading a subtitle or entering the chooser.
MPRIS reported 2,400,000 microseconds, but screenshot marker was
outside-seek instead of in-cue. Negotiated output was GLMemory RGBA,
320x180. Exact artifact 18328776899 (SHA256
754d2b551309393376bfe3155029d5488f8f351fef1e703476f9bc9f4e4b0c81)
was downloaded and the original pixel classifier rerun independently
on plain.png (SHA256
5b3c166598e4d44ed1cede5b8082959985d2d5cf855af35a3a575a9ff4658963):
1440x960, box (181,2,1257,606), zero white video pixels, all nine clock
center samples RGB (0,254,255). Cyan marks multiple outside-seek bands;
the screenshot does NOT identify an exact old frame timestamp or why
the frame was late. The position was queried after capture. No causal
attribution to the MPRIS cache or decoder.

The new debug-only opt-in fixture trace records bounded changed
observations on existing 33 ms transport updates and passive GTK
after-paint signals: monotonic nanoseconds, source generation, decoded
count, last sink sample PTS/stream time, pause and native paintable
attachment booleans. It neither requests a phase/tick/redraw nor
changes a seek. No filenames, titles, arbitrary text or clipboard. No
release trace. At most 256 records per process, identical observations
deduplicated; timing of extra diagnostic reads/logging can change a race.
After-paint and a last-sample observation are distinct from the pixels
actually displayed, not scanout evidence. Python logs the original seek
and screenshot monotonic times; on frame mismatch only, two bounded
read-only screenshots of the same owned window record later bands and
position, with ownership checked before and after. No refocus, repeated
seek, delayed acceptance, or changed first screenshot assertion.
The original failure is retained even if later pixels become correct.

Local tests: official Rust 1.92 rustc/std/rustfmt verified; 3 pure Rust
trace tests pass with opt-in off and on (strict warnings, concurrent exact
cap, dedup/identity), rustfmt and 56 Python driver/receipt tests pass.
AST comparison confirms all original subtitle assertions unchanged.
Full GTK/GStreamer Rust build and actual trace in CI are pending;
this is evidence instrumentation, not a product repair.

## Independent offscreen comparison

To test the hypothesis that a paused seek returned a stale sample in
the decoder alone, pilot.py uses the installed real GStreamer runtime,
playbin/appsink, same generated H.264 320x180 fixture filter and
position settle plus the existing 120 ms observation gap. It does not
construct the GTK/GL sink or use the product pipeline. On CPU4,
16 direct-paused seeks (A) and 16 playing→seek→paused (B) in ABBA order;
both the first and subsequent 200 ms actual appsink last-sample pixels
were in-cue in all 32 trials, position exactly 2.4 seconds. Median
position observation times 20.552 ms and 21.041 ms respectively.
No stale sample reproduced in this headless comparison; it cannot
exclude a native GL pipeline/GTK presentation race, nor justify removing
the product's pause/seek handling. No timing or behavior change derived
from these data. Raw SHA256
9d5bf64d4074c33c7612113c0a8cf654e746fd2aa7e78629506142efd865b8c8.

Reproduce in an owned Linux scratch directory with libgstreamer,
libgstapp, libgobject, H.264 plugins, ffmpeg/libx264 and CPU4:
copy the exact existing crates/jwm_video/tests/subtitle_pixel_region.py
beside pilot.py and run `taskset -c 4 python3 pilot.py`.
