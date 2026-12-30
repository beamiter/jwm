# Matched original Video cache/revisit witnesses

Pins exact baseline `fc3334e22f8c14ceef3a0243f9c541ffa232776c`
and product candidate `c2d7da69a59d330287fbed56f48a0e27a0a45254`.
The dedicated workflow builds their Release players and original unchanged
GStreamer integration test with identical Rust 1.92 settings. Each of
three ABBA blocks has four fresh sessions. In each, the existing real
`exact_revisited_tiles_validate_before_reuse_and_match_fresh_decodes`
test records 14 actual cached child mode receipts, matching fresh decode
pixels and timestamps, unchanged paused position and source replacement
refusal. It uses its original real worker wrapper: no decoder or validation
is substituted. Compare per-session medians of those cached/fresh times;
the 14 samples per session are correlated, not 14 independent sessions.

The existing native X11 driver runs with `--verify-revisit`. Every
session must pass its full original continuous-motion, calibrated exact
bucket, red/blue pixels, real playback state, pinned executable, altered
source rejection, child limit and Quit assertions. Its exact fixture source
hash and calibration must match across arms, and the summary checks
positive observed caption and matching blue pixel time. The visible
revisit is not alone proof that the actual GUI request used the cached
child path; the separate original integration test proves its own cache
route. Native timing includes input and observation overhead, not physical
scanout; compare six independent sessions per arm, not the product's
whole playback latency.

Local summary contracts pass, workflow YAML parsed. Actual native
acceptance requires completed raw worker and driver logs and verified
receipts; no result is asserted here.
