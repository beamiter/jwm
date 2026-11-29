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
incorrect intermediate frame appeared. A timeout fails the pilot. The optional
burst arm is described below. Cross-app measurements use the manual protocol.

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
paced median. CI runs the optimized arm on relevant pull requests and master
pushes, including changes to the decoder, preview UI, pilot or workflow.
A shallow push checkout without its previous tip also runs it. The CI order is debug then release; this is a small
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

## Large JPEG first open and return

Pass `--large` to the same driver to select the third listing row before the
timed Space. The process opens on blue, navigates to yellow with Ctrl+Page Down,
then returns to blue with Ctrl+Page Up. Each interval has its own pixel check
and label (`fresh-large`, `away`, `revisit-large`). CI runs this release scenario
with speculative reads disabled and enabled. Use `JWM_FILE_PREVIEW_PREFETCH=0`
to disable only speculative reads. Both arms exercise the decoded Fit cache.
After the timed center check, the driver locates the blue rectangle in the
window and verifies all three asymmetric white bars and intervening blue gaps.
Traced large-image trials require the bound revisit request to report a
decoded cache hit without a read or decode. The release `--rewrite` regression
uses its own disposable corpus copy. It writes a different valid JPEG of
identical byte length into the blue file's inode while yellow is displayed,
then checks for the new magenta pixels when navigating back.

Pass `--report NEW_DIRECTORY` to persist the manifest and append run metadata,
gesture starts, successful samples, burst observations and terminal status to
`events.jsonl`. Each event is flushed. If the process is killed, an unfinished
receipt may have a gesture without a completion or a final status. CI uploads
these directories as `quick-preview-receipts` even after a failed test.
The run record includes the tested executable SHA-256, GitHub SHA, X11 screen
geometry and configured renderer. The corpus manifest records dimensions,
compressed byte counts, image hashes and encoder versions.

With `JWM_FILE_PREVIEW_TRACE=1`, a reported run also saves the application
stderr separately for each trial. The two large-image CI arms enable traces;
the historical paced and burst arms use ordinary execution. Read internal
stage times relative to their request and compare them with the external
input-to-window-pixels interval. GTK frame callbacks and the Cairo/Xvfb
measurements do not supply physical presentation or GPU upload timings.

The release stage probe uses the same corpus and a separate private display.
It times in-memory JPEG decode, then drives GTK with already decoded Full and
Fit RGBA rasters. `stages.log` records each result. Use these controls for
attribution and the ordinary Files arm for product latency. The controlled
measurements come from independent runs and should not be added or subtracted
as if they were spans of a single frame.

For the in-memory decode measurements on a host without a display, build
the release example and run it against the generated large JPEG:

```sh
cargo build --release --locked --example preview-stages
target/release/examples/preview-stages "$fixture/corpus/images/03-large-blue.jpg" 5 --decode-only
```

The example reports the selected decoder, output dimensions and elapsed
time for each trial, alternating the order of Fit and Original.
