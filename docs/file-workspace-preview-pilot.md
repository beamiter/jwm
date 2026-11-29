# Files acceptance: browse a run of images in Quick Preview

Measure actual rendered preview content, not title, spinner or decoded-object arrival. This protocol does not report performance results.

1. Generate the six images in a new disposable directory. Use one generated copy across the apps under test and verify the manifest SHA-256 values; different encoders may produce different bytes. Use the images directory only and sort ascending by name. Confirm each app's configured preview service, shortcuts, viewport and recording settings.
2. Report fresh open separately: start with the first file selected and no preview visible. Time from the open gesture to the first frame with the matching central color and marker bars. No warm-up may populate this measured state unless disclosed.
3. Report paced browsing: from the already-open first preview, move through the next five images, waiting for each body to match before the next gesture. Record every input-to-content interval. JWM uses Ctrl+PageDown inside the preview; use each app's native route and count extra actions.
4. Report burst browsing: from the already-open first preview, send the same requests at a fixed cadence (choose and disclose it, e.g. 80 ms). Measure final gesture to correct final body. Log skipped intermediate images separately from a wrong body under the current selected item or title. A cleared placeholder is not a wrong image. Timeouts and wrong images are failed trials.
5. Record title/selection and body in a single capture clock. Use a central sample in the image, not an app theme or border. Preflight a tolerable color range per capture, not by tuning against observed failures. Keep same-host Linux results separate from Finder on macOS; disclose app/OS versions, GPU/display backend, filesystem, viewport size, capture rate, preview service, and observable cache state. Publish count, median and nearest-rank P95 per mode plus wrong/skipped/timeout counts and input actions; label small samples as pilots.

The third JPEG is large but within JWM's explicit 8 MiB, 8,388,608-pixel and 8192-per-axis limits. Do not expect a visible skip or delay in every run. If contention appears, add a separate deterministic worker barrier experiment before attributing it to image decode. A controlled barrier is evidence for queue behavior, not real latency.

## Run the JWM Linux pilot

The opt-in runner exercises fresh preview windows and paced rightward
navigation. It uses an isolated 24-bit Xvfb server and the normal native
Files binary. The clock starts before `xdotool` sends the key and ends at
the first sampled preview-window pixels matching five points around the
center. This includes input dispatch and polling overhead. It does not
inspect the heading, measure compositor presentation or prove that no
incorrect intermediate frame appeared. A timeout fails the pilot. Burst
and cross-app measurements remain a separate manual protocol.

From `crates/jwm_files`, build `cargo build --locked`. With Python/Pillow,
Xvfb, xauth, xdotool, libX11, and a private D-Bus session available:

```sh
fixture="$(mktemp -d)"
trap 'rm -rf -- "$fixture"' EXIT
python3 tests/make-preview-benchmark-corpus.py "$fixture/corpus"
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' bash -c '
  export JWM_FILE_PREVIEW_PRIVATE_DISPLAY="$DISPLAY"
  python3 tests/preview-x11-pixel-pilot.py "$1" "$2"
' preview-pilot "$PWD/target/debug/jwm-files" "$fixture/corpus"
```

“Fresh” means a fresh native Files process and closed preview before the
first gesture, not a cold filesystem cache: the fixture is generated
locally and its bytes are checked before the first trial. The displayed
results are for this controlled X11 profile, not Finder or a physical
display.

For a paired build-profile comparison, generate the fixture once, build
both `cargo build --locked` and `cargo build --release --locked`, then run
the same driver against `target/debug/jwm-files` and
`target/release/jwm-files` in fresh private Xvfb sessions on the same
runner. Report per-image values and sizes rather than ranking the pooled
paced median. CI runs the optimized arm only for pull requests changing the preview path,
pilot or workflow. The CI order is debug then release; this is a small
comparative pilot, not a randomized or cold-cache benchmark. The
`release` executable is an optimized test build, not necessarily the
same build as a distribution package.

## Rapid navigation (optimized X11 pilot)

Use the same six-image SHA-256 manifest in a dedicated Xvfb session. Run the
pilot with `--burst` on the optimized Files binary to start with the verified red
image, then send three real Ctrl+Page Down inputs about 50 ms apart (green,
large blue JPEG, yellow). Record the actual dispatch offsets and the sampled
image transitions. Do not require the intermediate images to paint. Require
the last request to paint yellow and watch for an older image reappearing
during a 350 ms sample window. This complements rather than replaces the
paced run and does not change Files behavior.

Dispatch times are recorded just before xdotool, and frame observation times
are samples of X11 backing pixels, not compositor acknowledgments. A missed
50 ms target is visible in the receipt. The test cannot rule out a frame
between samples and does not measure a physical monitor, prove that every
trial overlaps a decode, or establish a comparison with another file manager.
