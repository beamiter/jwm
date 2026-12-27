# Music search timing on a private X11 display

The runner profiles the revision in `music_latency_pair.BASE`. It uses the
existing seed, result publication observer, VM overlap test, queue activation,
X11 driver and ABBA order. Both builds already contain the row-reuse fix.
The original pinned experiments remain unchanged.

## Commands

Use a full checkout containing the base and the legacy observer pin
`8f66608876021fa7f69d801789770d4d99ff2d97`. Use Rust 1.92, GTK4,
GStreamer, Python AT-SPI, Xvfb, xdotool, GDB, FFmpeg and the native dependencies
from `.github/workflows/music-render-pair-x11.yml`. Each output path must be new.

```bash
bash crates/jwm_music/tests/run_music_latency_pair.sh /tmp/music-profile --profile
bash crates/jwm_music/tests/run_music_latency_pair.sh /tmp/music-pair
```

Profile mode needs only the observer patch. It collects 30 independent
sessions per renderer from the pinned base and produces no comparison.
Pair mode overlays **only** the current `crates/jwm_music/src/lib.rs`
containing the ranked query experiment and its test onto a second private
copy of the pin. It records the local detached commit, actual product diff,
observer diffs and binary digests. No updates to the source checkout or
remote refs are needed. Each renderer runs 15 ABBA blocks, 30 sessions per
arm. Each session contains normal, identical and superseded queries in that
order. These three observations are correlated within a session.

## Measurement

The timestamp origin is GLib monotonic time on Linux, in microseconds.
An edit may issue several changed signals. Only the generation submitted for
that final text counts. `input_to_change_ms` includes AT-SPI input and any
intermediate changes. `change_setup_ms` includes list deactivation and generation
advance. `coalesce_retry_ms` runs to the successful dispatch attempt. It includes
idle coalescing and any full-channel retries. There is no fixed debounce here.
`worker_queue_ms` spans dispatch to worker entry. `worker_ms` and `publish_ms`
retain the old inner timers. `query_ms` and `ui_publish_ms` are their outer
intervals including observation work. Avoid adding inner and outer values.

`send_to_receive_ms` includes the bounded event FIFO, main loop scheduling
and any earlier replies. `drains` identifies wake or periodic handling.
`notify_to_wake_drain_ms` is conditional on a wake drain at or after the
notification attempt. A prior wake may be coalesced. The periodic drain
can win. Neither case proves an independent wake per generation.

The first subsequent frame clock's before-paint and after-paint signals give
`frame_wait_ms` and `frame_ms`. This is a GTK frame interval including layout.
It cannot establish physical presentation or GPU completion. No frame is
forced. Independently, the process-bound library handle is checked **after**
the generation publishes. Re-read current row count, sensitivity, first-row
selection, showing label and title. `input_to_first_ms` is this observed upper
bound. `observer_lag_ms` includes log polling and any remaining input call.
The original whole-tree lookup and ordered title check run next and are
required for every accepted trial. `full_tree_retry_ms` includes prior failed
attempts. `full_titles_ms` includes the last state checks. `input_to_verified_ms`
includes the new first-row probe, so compare the two new arms directly.
Frame and AT-SPI intervals overlap. Subtract timestamps per generation before
computing medians and nearest-rank P95 values.

## Acceptance

Private profiles, separate session buses and Xvfb displays, fatal GTK
criticals and both native row and queue fixtures are mandatory. The runner
checks initial and final catalog digests, the registered root and its device
and inode, queue order, identity, cursor and Ctrl+Return selection across
shutdown. A real interrupted SQLite VM must be observed. The default renderer
must differ from Cairo. The native runner stops on failure, retains partial
evidence and never fills a missing slot by retry. Contract fixtures only
exercise the validator. They are never performance evidence.
