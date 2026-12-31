# X11 backend parity

JWM has two native X11 transports: `x11rb` (`backend-x11rb`) and `xcb`
(`backend-xcb`). `src/backend/x11` is their shared window-management and
compositor implementation, not a third selectable backend. Both transports
must expose the same observable behavior through `backend::api`.

## Contract and ownership

| Surface | Shared contract / implementation | Transport-specific coverage |
| --- | --- | --- |
| Window lifecycle, configure, stacking, EWMH | `x11/wm`, backend API | Existing lifecycle, event-coalescing, property and method-parity tests |
| Native map notifications | Collapse an adjacent root/client delivery pair before compositor and WM dispatch | Both private Xvfb tests verify two native deliveries become one map, unmap/remap survives and synthetic SendEvent maps retain both deliveries |
| Runtime compositor registration | Pipeline geometry, attributes and compositor metadata in bounded batches of 32 windows | Both transports preserve independent failures, absent properties, complete state-list checks and override-redirect metadata in private Xvfb regressions |
| Live title refresh | Deliver the first native title update immediately and retain the last update in each bounded continuous burst | Both private Xvfb regressions verify 20 writes cause two title reads, with real native boundaries, ordering and fair continuation |
| Drag-start reads | Pipeline live GetGeometry and QueryPointer before move, resize or tracking grabs | Shared private Xvfb cases compare sequential values after geometry and pointer changes, with invalid/destroyed-window recovery |
| ICCCM focus negotiation | Read WM_HINTS and WM_PROTOCOLS together for every focus change | Private Xvfb covers all four input models, actual focus and WM_TAKE_FOCUS messages, live property changes and bounded protocol prefixes |
| WM startup ownership | Root `SubstructureRedirect` must be accepted before publishing WM properties | X11RB now checks exclusive event-mask claims synchronously, matching XCB |
| Pointer grabs and capture endpoints | Continuous motion, button press/release coordinates, shared capture policy | The X11RB capture-motion regression now runs automatically on a private Xvfb server |
| Pointer warping | Root coordinates must actually move the pointer when the capability is advertised | Real-server root-warp round trips for both transports; X11RB no longer inherits a no-op |
| Compositor, effects, recording and screenshots | Shared X11 compositor and capability delegation | Shared implementation and existing parity guards; GPU/driver behavior still needs hardware validation |
| Toast input regions | Replace the overlay INPUT shape, restore click-through on dismissal | Both XCB adapter layers implement the required hook; real-server replacement, clearing, failure and retry checks run for both transports |
| Client shapes | Apply only the bounding shape to composited pixels. Preserve independent input regions | Both transports read a real client's pre-existing, empty and restored bounding regions in isolated Xvfb tests |
| Clipboard | Text/PNG, TARGETS, MULTIPLE, TIMESTAMP, INCR, SAVE_TARGETS | XCB rejects empty/multiple-value INCR size headers without indexing an empty list; malformed-transfer drain/recovery regression |
| Outputs and gamma | RandR monitor and CRTC fallback IDs preserve connector metadata and target the same CRTC | X11RB fallback preserves EDID/HDR metadata and accepts CRTC IDs for gamma; real-server property/gamma fixtures |
| Cursors, keys, window properties | Shared semantic helpers and complete backend API overrides | Bidirectional method-parity guard for WindowOps, InputOps, PropertyOps, OutputOps, KeyOps, EWMH, colors and cursors |

The compositor's input-shape hook is mandatory, so a future transport cannot
silently inherit a successful no-op. Both implementations destroy temporary
XFixes regions even when applying the shape fails. They report server rejection
so the compositor does not cache an unapplied shape as successful.

Normal clients subscribe to `StructureNotify` while the WM also subscribes
to root `SubstructureNotify`. One map therefore produces two adjacent native
`MapNotify` deliveries with the same window and sequence, addressed to the
client and root respectively. Both transports previously dispatched both,
repeating compositor geometry and metadata queries and the WM mapping callback.
The shared map-notification tracker consumes the second half of that exact
pair before dispatch. It uses constant storage and preserves pairs across
prefetch and fairness boundaries. Any intervening event breaks the pair.
Different windows, sequences, override-redirect flags or delivery identities
are retained, as are all synthetic events. An unmap always permits another
mapping even when the server sequence has not advanced. The regression
records both raw deliveries and verifies the downstream map count. It does
not measure end-to-end map latency.

Live terminal and browser title bursts preserve their first refresh at the
original dispatch point. Consecutive native `NewValue` notifications for the
same window and title atom then replace one pending tail. The tail is delivered
before another raw event, at an empty queue or when the existing raw budget is
spent. No timer or cross-batch value cache is introduced. `_NET_WM_NAME` and
`WM_NAME` remain distinct keys. Deletion, synthetic `SendEvent`, another atom or
window, ignored raw events and protocol errors all break a burst.

The private Xvfb tests exercise both real event sources and actual property
reads. The original baseline performs 20 reads for 20 queued title writes.
The regression now requires two reads, preserving the first refresh and the
final value. Shared native scenarios check callback order across other
properties and windows, ignored `CreateNotify`, deletion, synthetic delivery,
legacy/modern title changes, idle boundaries and a 130-write backlog that
must continue in later fair dispatches. This measures reduced refresh work,
not end-to-end title latency. X11RB keeps its per-event lifecycle and ID cleanup
order, including the pending lifecycle guard while a title tail is delivered.

Starting a move, resize or tracking gesture queues `GetGeometry` and root
`QueryPointer` together before awaiting either reply. Both transports previously
waited for geometry before issuing the pointer read. Each gesture still reads
live values and retains the original cursor and pointer-grab sequence. Both
replies are consumed on failure, with the geometry error taking precedence.
The public geometry and pointer getters keep their individual contracts.

`native_interaction_start_snapshot_matches_sequential_reads` runs the same
private Xvfb cases for both transports, including position, size and border
changes, pointer positions, invalid targets, recovery after a failed pair and
a destroyed window. The ignored `native_interaction_start_snapshot_roundtrip_benchmark`
compares sequential and pipelined reads using each transport's own library and
connection in alternating order. It measures the read pair, excluding cursor
installation, the grab and compositor presentation.

After a tracked press crosses the drag threshold, both X11 transports
apply that first motion relative to the press. A single motion followed
immediately by release therefore moves or resizes the window by the full
pointer displacement. Run `scripts/test-drag-start-x11.py` on a private
display with `JWM_DRAG_TEST_BACKEND=x11rb` and again with `xcb`. The script
creates its own display and checks geometry after release.

Every ordinary focus change reads `WM_HINTS` and `WM_PROTOCOLS` before
waiting for either reply. This removes the second serial property wait from
both transports without caching client state between focus changes. InputHint
continues to control `SetInputFocus`, and `WM_TAKE_FOCUS` remains independent.
The existing public window-operation methods use the same message sender,
including their original timestamps and checked/asynchronous error handling.
Submission failure retains the individual-getter fallback.

Both reads retain their original limits of 20 hint words and 1024 protocol
atoms. Missing, malformed and failed replies keep the getters' defaults. A
long protocol list preserves the existing membership check in the returned
prefix. The private-server regression covers all four ICCCM input models,
focus and client-message delivery, changes between consecutive negotiations,
missing properties, malformed fields, truncated lists and a destroyed client.
The separately ignored `native_focus_properties_pipeline_roundtrip_benchmark`
compares sequential and pipelined property reads in alternating order. It
reports property-pair latency and does not measure end-to-end focus latency.

When enabling compositing at runtime, both transports pipeline geometry,
attributes, `WM_CLASS`, `_NET_WM_BYPASS_COMPOSITOR`, `_GTK_FRAME_EXTENTS` and
`_NET_WM_STATE` before waiting for replies. Each batch contains at most 32
windows and 192 requests. The existing per-property caps remain in place,
including 1024 bytes for class and 4096 atoms for state. State payloads are
decoded and discarded as each batch completes. This replaces four sequential
metadata reads per window with the bounded pipeline.

A successful geometry remains usable when another reply fails. Only failed
fields retry through the existing per-window getters. Successfully absent or
malformed properties retain the getters' default semantics, so missing optional
metadata does not add another round trip. Both transports reuse the existing
class and complete state-list decoders and preserve frame-extents parsing. Failed geometry skips
that window independently, and a batch submission failure retains the
individual-query fallback. Later property events refresh the live metadata.

The private Xvfb regressions cover normal and override-redirect windows,
missing windows and drawable-only geometry. The registration metadata test
crosses a batch boundary and checks Latin-1 classes, absent properties, wrong
types and formats, short extents, a complete state list exactly at the cap,
and a truncated list that contains fullscreen in its returned prefix.
These checks establish protocol behavior. Runtime latency still needs
measurement.

Protocol mechanics need not be identical. XCB uses native checked requests;
X11RB can queue ordinary updates and reports asynchronous errors through its
event loop. Exclusive WM ownership and shape-cache success are correctness
boundaries where the server result must be observed. Inactive tray-host code
and the independent X11RB remote helper are not missing XCB WM features.

## Validation

Install the dependencies documented in `CONTRIBUTING.md`, including Xvfb. The
native tests launch private servers using the existing `IsolatedXvfb` fixture;
they never inject input into the active desktop and do not require `DISPLAY`.

On a graphical host with Xephyr, `jwm-tool nested-smoke --backend all --json`
also compares the shared [window policy](compatibility.md#platform-matrix)
against each available nested Wayland host. The X11 differential still
checks exact pixel geometry. Each run uses a private configuration with the
desktop shell, status bar and desktop clock disabled. This keeps panel
sensors and late-starting clock windows out of the measured client set
without filtering any windows from the comparison.

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --lib --bins --tests --no-deps -- -D warnings
EGL_PLATFORM=surfaceless JWM_REQUIRE_HEADLESS_GL=1 scripts/test.sh --lib --bins --tests

for backend in backend-x11rb backend-xcb; do
  RUSTFLAGS='-D warnings' cargo check --locked --all-targets \
    --no-default-features --features "$backend"
  scripts/test.sh --no-default-features --features "$backend" --lib --bins --tests
done
```

The test wrapper supplies `--locked` itself. A sandbox must permit private Unix
sockets and child-process cleanup for Xvfb and the process-boundary tests.

To compare accessibility effects on both backends, build JWM with X11RB
and XCB enabled. This check needs Xvfb with GLX, a C compiler, X11 and Xext
headers, xmessage, xdotool, dbus-run-session and Pillow with XCB support.

```sh
python3 scripts/test-accessibility-startup-x11.py --jwm target/debug/jwm
```

Each case starts a fresh private display. It checks the three color vision
corrections and the magnifier individually, then disables and reenables
each effect. A separate case enables the magnifier for the first time on
reload. Testing one effect at a time catches startup errors that a buffer
allocated for a second effect can hide.

For [directional focus](keyboard-shortcuts.md#directional-window-focus),
use xterm and xdotool with a private two-monitor Xvfb desktop. The test
checks the server's actual keyboard focus after Super+arrow and IPC actions
in grid and scrolling layouts. The separate benchmark compares the two
property reads independently of the keyboard and layout code.

```sh
cargo build --locked --no-default-features --features backend-x11rb,backend-xcb --bin jwm --bin jwm-tool
for backend in x11rb xcb; do
  JWM_DIRECTION_TEST_BACKEND="$backend" python3 scripts/test-directional-focus.py
done
scripts/test.sh --no-default-features --features backend-x11rb,backend-xcb --lib -- \
  native_focus_properties_pipeline_roundtrip_benchmark --ignored --nocapture --test-threads=1
```

Xvfb protocol round trips and surfaceless software rendering do not establish
physical-monitor HDR/gamma behavior, driver-specific GLX/EGL presentation,
interactive toast rendering, capture/video quality, or real Wayland session
behavior. Those require the hardware/session checks in
[`hardware-validation.md`](hardware-validation.md).
