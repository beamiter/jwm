# Terminal reveal focus: evidence and reproduction

This investigation concerns the private X11 terminal fixture's preparation
phase. A timeout named `terminal reveal focus` does not by itself establish
that JWM received a reveal request and subsequently lost native focus. The
instrumentation and controlled tests below distinguish input delivery,
scratchpad visibility, managed focus, native X11 focus, and animation state.

No production focus policy is changed by this investigation. A new production
fix requires a failing state transition or native trace that identifies the
incorrect behavior. A successful later run does not make the historical
failure disappear, and a historical failure does not prove current master
still fails.

## Historical evidence

| Evidence | Identity and observed result |
| --- | --- |
| Player PR | [#458](https://github.com/beamiter/jwm/pull/458), head `98e464a10cd93c49d21240b95d71ba67900cd51d` |
| Failed CI | [run 46610852016, job 142515400345](https://github.com/beamiter/jwm/actions/runs/46610852016/job/142515400345): 8,821 main Rust tests passed; the native fixture then timed out at `scripts/test-terminal-exit-x11.py:461` |
| Actual failed checkout | `e32ad50ccd4529514200d19e00f029f4dfe1b027`, the synthetic PR merge commit printed by the job's `git log`, distinct from PR head `98e464a…` |
| Failed run base | `1b3907f23603714289df6b2164b20871f97243ab`, from the run's PR metadata |
| Failure archive | [artifact 15472290679](https://github.com/beamiter/jwm/actions/runs/46610852016/artifacts/15472290679), ZIP SHA-256 `a125790ea82ba37626f7796e7437779634bd750cddde924043a0e836c7d20465` |
| Independent player acceptance | [run 46610852087](https://github.com/beamiter/jwm/actions/runs/46610852087), successful; this is separate from terminal focus acceptance |
| Later successful master CI | [run 46635488595](https://github.com/beamiter/jwm/actions/runs/46635488595), head `c71033bbca5a648967f834fab51853a44ff1baac`; its terminal exit step passed |
| Master inspected for this change | `edd2bd22b06edad26eb9e7de4a41c1356c818507` |

The archive contains only the first `x11rb`/`above` preparation failure. Its
`report.json` has `samples: []`; there are no captured PNGs. Therefore this
archive contains no successful above-overlap measurement, PiP case,
fullscreen case, override-redirect case, or XCB execution.

The report identifies the executable by SHA-256
`6d5a44d3ab7d4d3888794827b0cf126e8b343241644cd343f725470e4822df6f`
and the Python fixture by SHA-256
`2860eaa3ccfbff612130ad7c4fed4c0157895bd65958068fe07bf502811bb357`.
The fixture used software GL with a 1,000 ms animation. Native XIDs and JWM
managed IDs are distinct: the terminal was PID `22656`, native XID
`0x1000001`, managed ID `6`; the above background was native XID `0x1200001`,
managed ID `7`.

### What the retained log establishes

The artifact's `jwm.log` has no per-event timestamps. Its ordering is:

1. Lines 109–128 spawn, map and bind the terminal scratchpad to its exact PID.
2. Lines 139–156 map the above background and execute `focus_window` for
   managed ID `7`.
3. Line 160 logs one fallback terminal-command lookup. Line 161 then logs
   `terminal dismissal first frame: rendered=true`.
4. Subsequent compositor records keep native focus on `0x1200001`.
5. At cleanup, line 174 records the terminal at `1024x640+-2060+80`, the hidden
   parking geometry. The following BadWindow errors occur while destroyed
   producers are being cleaned up; they do not establish an earlier cause.

The original preparation sends a hide hotkey when terminal tags are nonzero,
waits 1.2 seconds, sends another hotkey, and waits for managed focus. It does
not record whether each chord reached JWM or which toggle branch ran. The
name-only toggle's fallback warning appears once, although this code path
logs on each fallback lookup. Together with the single dismissal and hidden
final position, this supports a missing-input or phase-inversion hypothesis.
It does not prove which chord was lost, whether Xephyr forwarding or JWM
dispatch was responsible, or that a reveal ever occurred.

The original Python file has the same Git blob
`f4e466b0bd1eb53cda0c067840bf9cea677223c4` at the PR head, actual failed merge,
successful master and inspected master. The relevant scratchpad code already
hides according to visibility,
sets tags to zero before releasing focus, samples visual position before
reversal, and reveals through `reveal_and_focus`. Visible-but-unfocused is
not a special "focus instead of hide" toggle policy.

### Source history does not identify a focus fix

Git object comparisons across failed merge `e32ad50…`, successful master
`c71033b…`, and inspected master `edd2bd2…` show identical objects for
`src/jwm`, `src/jwm.rs`, the X11/XCB/X11RB backend directories,
`src/core/animation.rs`, `src/config.rs`, the terminal fixture, and its
`eva/tests/desktop-ipc.py` helper. For example, the `src/jwm` tree is
`87fc92d3233e42fc50e65751821196fb3f338c52` at all three revisions.

The failed and successful historical revisions also have identical root
manifest, lockfile and main CI workflow objects. Their source differences
are confined to `src/backend/fbo_presentation.rs` and five Wayland rendering
files. From successful `c71033b…` to inspected `edd2bd2…`, the files under
`src/` have no changes, while the root manifest, lockfile and CI workflow change. These
comparisons do not establish a terminal focus repair between the failed and
successful runs, or establish that the historical failure persists.

## First diagnostic matrix: actual hosted results

The first matrix used four arms per OS/backend pair. Its results were read
from each artifact's `arms.tsv`, full `report.json`, and `provenance.json`:

| Run and exact source | Passed arms | Failing direct-X11 arms | Overall result |
| --- | --- | --- | --- |
| [Candidate 46785969150](https://github.com/beamiter/jwm/actions/runs/46785969150), `4aa72f890d59f3dadc09ca0ebecbc89359b91016` | 14/16 | Ubuntu 24.04/XCB and Ubuntu 22.04/X11RB | Failed |
| [Master 46786398663](https://github.com/beamiter/jwm/actions/runs/46786398663), `defdce82bf4899448c601aaea4dd97e9ff70d46a` | 12/16 | Both backends on both OSs | Failed |

In **both runs**, every original baseline, traced baseline and controlled IPC
arm passed. The baseline/trace reports include above, PiP, fullscreen and
override-redirect pixel sampling. On master, these contain 22–30 frames per
case. Every master IPC arm completed all three layers with nine observations
per layer. Passing IPC or pixel results do not override a failed direct-input
arm; both workflows correctly remained failed.

| Run | Ubuntu 24.04 artifact | Ubuntu 22.04 artifact |
| --- | --- | --- |
| Candidate 46785969150 | [15559537645](https://github.com/beamiter/jwm/actions/runs/46785969150/artifacts/15559537645) | [15560087730](https://github.com/beamiter/jwm/actions/runs/46785969150/artifacts/15560087730) |
| Master 46786398663 | [15558873274](https://github.com/beamiter/jwm/actions/runs/46786398663/artifacts/15558873274) | [15560392853](https://github.com/beamiter/jwm/actions/runs/46786398663/artifacts/15560392853) |

All six failing arms stop at the first above-background `focused-hide`
transition. The terminal remains visible with tags `1`, and both managed and
native focus remain on native XID `0x1000001`. Each complete WM trace contains
41 records with `overwritten=0` and `export_omitted=0`: initial spawn/reveal,
background and terminal focus, and animation completion, but no subsequent
toggle or retained key-press event for the submitted direct XTEST chord.
The Python journal records the command and its return; command return is
not evidence that the expected binding ran. Later controlled transitions
were not reached.

This is a failure before the expected normalized shortcut/toggle dispatch,
not evidence of a completed reveal losing focus. Crucially, **that recorder
kept only Alt-modified key presses**. A missing modifier could therefore
produce real key events that were filtered out. Absence from these 41-event
traces does not prove that no raw X11 key events arrived, or distinguish
key mapping, modifier state, grabs, routing and backend filtering. The new
unfiltered key-event option and separate input audit below address that
evidence gap. These new direct-injection failures are not asserted to be the
same fault as the original host-to-Xephyr reveal timeout.

The ordinary [master CI run 46786398425](https://github.com/beamiter/jwm/actions/runs/46786398425)
also ran at `defdce82…`. Its Check, Clippy, and test job
[`143137489823`](https://github.com/beamiter/jwm/actions/runs/46786398425/job/143137489823)
passed, including 8,830 main Rust tests (66 ignored) and the four original
terminal exit executions. All seven backend feature-profile jobs passed.
The overall workflow was not green: the separate Native applications job
failed on existing `jwm-apps` atomic-method deprecations and new Clippy
`chunks_exact_to_as_chunks` diagnostics. Those files are outside this focus
change; that failure must not be reported as terminal acceptance failure or
as a fully successful master workflow.

## Recording without changing the baseline input sequence

`--focus-trace` opts into a bounded Python event journal and sets
`JWM_TERMINAL_FOCUS_TRACE=1` for the owned JWM instance. Rust records a bounded
2,048-event ring with monotonic timestamps, sequence numbers and an
`overwritten` count. Its diagnostic IPC query is `get_terminal_focus_trace`.
Export preserves the newest contiguous tail within a 512 KiB record budget,
leaving room for the response envelope below the IPC's 1 MiB limit. The
separate `export_omitted` count identifies records still in the ring but
excluded from this response; it is not folded into the ring overwrite count.

The recorders retain existing dispatch and observation boundaries. They do
not add hotkey retries, sleeps, input acknowledgments, forced focus, or X11
round trips to the baseline sequence. Rust records in memory; the harness
reads its trace after the case or on failure. Per-event diagnostic file
writes and PNG compression are kept outside the measured animation loop.
Enabling a recorder still has a cost, so trace and untraced runs remain
separate experimental arms.

`JWM_TERMINAL_FOCUS_TRACE_RAW_KEYS=1` additionally retains every normalized
KeyPress and KeyRelease delivered to the controller, including events with
no Alt bit. It requires the main trace flag; the response's `raw_keys` field
states whether it is active. The controlled direct-X11 fixture enables this
option, while the ordinary traced baseline retains the Alt-only filter.
This is an explicit private-fixture diagnostic, not a default typing log.
MappingNotify events and mapping/regrab boundaries are also recorded.
The packed key detail retains keycode, modifier state and X server timestamp;
for releases, a separate presence bit distinguishes unavailable modifier
state from a known zero mask. It does not invent modifier state that the
X11 adapter cannot supply.

Inspect the retained events in this order:

| Boundary | Question |
| --- | --- |
| Python hotkey start/return | Was each intended input submitted, and during which preparation phase? |
| JWM key receipt and dispatch | Did JWM receive the chord and invoke the configured toggle? |
| Scratchpad toggle decision | Did it take hide or reveal, for which managed client and visibility state? |
| Client/root focus requests and X11 events | Did managed selection and native focus converge on the same live terminal, or was focus explicitly returned to the root? |
| Animation start, replacement and completion | Could a previous Hide completion or stale crossing/focus event override newer state? |
| Failure snapshot before cleanup | Was the terminal hidden, mapped, offscreen, selected, or already destroyed? |

Retain process/window identities, per-phase observations, native focus,
monitor state, generated configuration, binary/fixture hashes, trace overflow,
export omission, and failure diagnostics. Either nonzero omission count
limits what absence from the trace can establish. JWM's managed focus and
X11's actual input focus must be reported separately. Host focus on the
Xephyr window is another independent
boundary for the baseline's host-to-nested input path.

The harness writes these sections in `report.json` when applicable:

- `mode`, `focus_trace_enabled`, and `focus_repro_transport` identify the arm.
- `focus_journal` contains the Python ring, clock, capacity, total count,
  overwritten count, active case/phase, and retained records.
- `wm_focus_trace` contains JWM's diagnostic response collected before cleanup,
  including `total_events`, `overwritten`, and `export_omitted`.
- `focus_cases` contains controlled-case observations, including terminal
  state and native focus for each phase. Observations preceding a failed
  controlled step remain in the report, together with its failing case/phase.
- `failure` and `failure_probes` retain the exception plus best-effort managed
  windows, monitors, scratchpads, native focus/active window, terminal geometry,
  and host focus/Xephyr geometry. Individual probe errors remain evidence;
  diagnostics must not turn a failed test into a pass.

The failure path does not add a synchronous screenshot probe that could block
on Xlib; previously captured animation images are still retained.
Failure-only probes also run for the untraced baseline, strictly after its
failure, while normal baseline operation keeps tracing disabled. A successful
traced arm must yield an enabled, nonempty, valid WM trace; a missing or
malformed trace fails the arm. Validation requires a contiguous final tail
and `len(records) + overwritten + export_omitted == total_events`. Diagnostic
failure never replaces an earlier primary behavioral failure.

## Deterministic contracts and controlled native cases

The `scratchpad_reveal_tests` module uses the production state transitions
with an instrumented backend and explicit animation timestamps. The added
`terminal_reveal_focus_survives_layer_and_animation_event_orderings` regression
covers 18 combinations of above/PiP/fullscreen backgrounds, compositor mode,
and exit phase. It checks a visible-unfocused hide, stale FocusIn/Enter events,
reveal identity/focus, and late animation completion after a newer focus
decision. These unit results are state-machine evidence, not desktop evidence.

`--focus-repro` runs a separate controlled native sequence over above, PiP and
fullscreen backgrounds. It checks focused, unfocused, hidden, reveal and
reversal states against managed and native X11 focus. It implies trace
recording. Two transports isolate different boundaries:

| Arm | Input path and purpose |
| --- | --- |
| Baseline | Existing host XTEST → Xephyr → JWM path and unchanged pixel/focus assertions |
| `--focus-trace` | The same baseline input sequence with bounded event recording |
| `--focus-repro --focus-repro-transport ipc` | Production toggle via the private IPC socket; removes keyboard transport from the controlled sequence |
| `--focus-repro --focus-repro-transport x11` | XTEST directly into the owned nested X11 display; exercises JWM key dispatch independently of Xephyr's host forwarding |
| The direct-X11 command plus `--focus-input-audit` | Separate observer arm with native keymap/modifier snapshots and key-event witnesses in the owned producer windows |

The controlled native sequence is distinct from the pixel gate. A requested
mid-animation input is not proof that a loaded runner processed it at the
midpoint; consult retained timing and animation events. Exact animation-event
ordering is supplied by the Rust tests. Do not relabel an input transport
failure as a rendering regression, or replace a failed baseline result with a
passing IPC result.

### Separate input-audit observer

`--focus-input-audit` requires `--focus-repro` and keeps the existing direct
xdotool chord unchanged. A persistent Xlib connection records bounded native
snapshots around input: chord keycode/keysyms, modifier assignments, currently
down keycodes, XKB state, native focus, and the start/end monotonic time of
each snapshot. The owned producer windows additionally retain bounded
KeyPress/KeyRelease records. These appear in `report.input_audit.snapshots`
and `report.input_audit.receivers`, with producer `*-input.json` witnesses
retained in the artifact.

Controlled direct commands also retain bounded stdout/stderr and the exit
code in `input_commands`; a successful xdotool exit is not sufficient to
rule out an ignored-token warning. Audit-only cleanup drains the receiver's
last queued input and waits for its atomic evidence export before stopping
the private display server. Neither step resubmits input.

This observer is deliberately a separate arm. Snapshot queries add X11 round
trips, and selecting key events on a producer can change propagation of
ungrabbed events. An audit-only pass must not be treated as repair of an
unaudited failure. The original baseline and unaudited controlled arm stay
present, with no input retry, extra sender, forced focus or relaxed assertion.
Console output summarizes large arrays; the artifact's `report.json` retains
the complete bounded records and omission counts.

## Run the matrix

Use Python 3.11 or newer and Pillow. The hosted workflow fixes Python at 3.12
and Pillow at 11.3.0 on both OS images. Native dependencies include Xvfb,
Xephyr, xdotool, dbus-run-session, libX11 and software Mesa. The fixture owns
its display servers, session bus, producer processes and HOME/XDG directories.

```sh
cargo fmt --all -- --check
cargo clippy --locked -p jwm --no-default-features \
  --features backend-x11rb,backend-xcb --lib --bin jwm --bin jwm-tool -- -D warnings
cargo test --locked -p jwm --no-default-features \
  --features backend-x11rb,backend-xcb --lib scratchpad_reveal_tests
cargo test --locked -p jwm --no-default-features \
  --features backend-x11rb,backend-xcb --lib terminal_focus_trace
python3 scripts/test-terminal-exit-x11-harness.py -v
cargo build --locked -p jwm --no-default-features \
  --features backend-x11rb,backend-xcb --bin jwm --bin jwm-tool

python3 scripts/test-terminal-exit-x11.py --jwm target/debug/jwm \
  --backend x11rb --output artifacts/focus-x11rb-baseline
python3 scripts/test-terminal-exit-x11.py --jwm target/debug/jwm \
  --backend x11rb --focus-trace --output artifacts/focus-x11rb-trace
python3 scripts/test-terminal-exit-x11.py --jwm target/debug/jwm \
  --backend x11rb --focus-repro --focus-repro-transport ipc \
  --output artifacts/focus-x11rb-repro-ipc
python3 scripts/test-terminal-exit-x11.py --jwm target/debug/jwm \
  --backend x11rb --focus-repro --focus-repro-transport x11 \
  --output artifacts/focus-x11rb-repro-x11
python3 scripts/test-terminal-exit-x11.py --jwm target/debug/jwm \
  --backend x11rb --focus-repro --focus-repro-transport x11 --focus-input-audit \
  --output artifacts/focus-x11rb-repro-x11-audit
```

Repeat the five native commands with `--backend xcb` and separate output
directories, without rebuilding between arms. The dedicated
[`terminal-focus-race.yml`](../.github/workflows/terminal-focus-race.yml)
workflow now runs all five arms for both backends on Ubuntu 24.04 and Ubuntu 22.04.
Each runner builds once from the same checked-out SHA, then reuses that exact
binary across its ten native arms. The first results above predate the fifth
audit arm and unfiltered key recording. Binary hashes may differ between OS
images; source identity and toolchain/OS/package metadata are retained in
`provenance.json`.

The workflow accepts relevant master and `fix/terminal-reveal-focus` pushes,
plus manual dispatch. Native arm failures do not prevent the remaining arms
from being attempted, and any failed arm fails the job. It does not retry a
failed behavioral test or extend the fixture's focus/pixel deadlines. The
runner matrix uses `fail-fast: false`, and every job attempts artifact upload.
`arms.tsv` distinguishes executed results; an omitted arm is not a pass.

## Evidence status and limits

The historical failure archive, subsequent successful master run, and the
first two diagnostic matrices have been inspected. Local validation of the
initial investigation changes passed the
X11-only Rust library check, all 45 `scratchpad_reveal_tests` (including the
new 18-combination test), all four `terminal_focus_trace` tests, and 25 offline
Python harness tests. `cargo fmt --all -- --check` and the focused X11-only
library, `jwm` and `jwm-tool` Clippy targets passed with `-D warnings`.
Workflow YAML, embedded Bash syntax and all-arm failure aggregation were also
checked. Those initial test counts correspond to the first investigation;
the additional raw-key/audit contracts require their own validation record.

Local Xvfb startup was blocked by the execution environment's Unix-socket
capability, so no local native-display pass is claimed. Hosted evidence is
the completed mixed pass/fail matrices above. The follow-up raw-key/input-audit
matrix has not yet supplied a native result here. No result establishes that
the historical intermittent failure is fixed or continuously reproducible.
Record the exact new commit, run IDs, executed arms and outcomes when
collecting new evidence.

Interpret an untraced failure with a traced success as possible recorder or
scheduler sensitivity, not proof of repair. Compare the earliest divergent
phase, native focus, animation state and host package versions before
proposing a production change. Preserve original failing artifacts when
adding a patch, and rerun the same matrix on the patch SHA.

All native results here concern owned X11 servers and software GL. They do
not certify physical GPUs, physical keyboard delivery, Wayland, session
locks/password screens, or input-to-photon latency. Existing full-animation
pixel, override-redirect and stacked-output acceptance remains in the main
CI workflow; this focused matrix supplements those gates.
