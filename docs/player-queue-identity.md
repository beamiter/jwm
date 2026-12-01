# Player queue identity and native acceptance

## Audited baseline

- [PR #451](https://github.com/beamiter/jwm/pull/451), head
  `5235ca8c7750463ee8cb7b16441066297a242758`, merged as
  `66c7e59fd8bda2324b56b8854f3c840c1550220c`.
- [Run 46519399691](https://github.com/beamiter/jwm/actions/runs/46519399691),
  [job 142203738652](https://github.com/beamiter/jwm/actions/runs/46519399691/job/142203738652):
  success on that PR head. The actual log installs mpv `0.37.0-1ubuntu4`
  on Ubuntu 24.04, runs both shipping GIO desktop entries, and reports three
  successful native interaction tests in 12.224 seconds. The queue test
  includes the duplicate occurrence moved across pages. It does not contain
  the new deletion, lookup/write, or empty/insertion interleavings below.
- This follow-up starts from master
  `f1758fd2173d4d38f20beec2b265e984a6a98305`. Its subsequent subtitle changes
  and existing tests are retained.

## Identity contract

mpv assigns `playlist/N/id` uniquely for the lifetime of its core. A filename,
display title, visual row, and playlist position are not an entry identity.
Deleting and re-adding the same pathname creates a different occurrence.
Lua rows are one-based; `playlist-pos` is zero-based, hence `row - 1`.

`playlist-pos` / `playlist-current-pos` and `playlist-playing-pos` also have
different meanings. A client can point current at another row without
switching the decoder. Writing the same nonnegative `playlist-pos` back is a
no-op, even in that split state. Writing `-1` can stop playback. `playlist-clear`
retains the playing entry; the tests use `stop` and assert an empty native
playlist when they require a truly empty queue.

References: [mpv playlist properties](https://mpv.io/manual/stable/#property-list),
[v0.37.0 input and property documentation](https://github.com/mpv-player/mpv/blob/v0.37.0/DOCS/man/input.rst),
[v0.37.0 playlist setters](https://github.com/mpv-player/mpv/blob/v0.37.0/player/command.c).

## Findings and changes

### A fresh Lua snapshot does not make a later position write atomic

#451 captures the drawn entry's ID and resolves that ID again at activation.
This correctly handles a queue mutation that precedes the last snapshot.
However, another client can mutate the core after the snapshot and before
`set_property_number('playlist-pos', index)`. A duplicate at the old index can
then be started and unpaused. Lua observer delivery is not a lock on the core.

`play_queue_entry` now resolves the ID and uses `mp.commandv` with
`no-osd expand-properties set`. The core expands an ID comparison and performs
the setter under the same lock. Only a matching ID receives the position write.
On a mismatch the command writes the current pause value back to itself. It
does not write a stale position or write `-1` back to playlist-pos.

The resume command independently checks the ID and raw `current == yes` in
the core. If a queue mutation invalidates the resolved location between these
operations, the player may remain paused. Each command's failure is checked
before continuing. There is no asynchronous retry that can select a replacement
entry, and there is no filename or table-equality fallback.

This uses integer-only expressions: missing, noninteger, negative, nonfinite,
string, or greater-than-`2^53-1` IDs are rejected. Zero remains a valid exact
integer. Formatting uses decimal integers rather than scientific notation.

The locking and expansion behavior was checked in the version used by the
baseline CI: [client.c](https://github.com/mpv-player/mpv/blob/v0.37.0/player/client.c),
[command.c](https://github.com/mpv-player/mpv/blob/v0.37.0/player/command.c), and
[m_property.c](https://github.com/mpv-player/mpv/blob/v0.37.0/options/m_property.c).
This is a guarantee for each guarded synchronous setter, not one transaction
covering the entire Lua input callback. A semicolon command list is deliberately
not used as an error gate: mpv does not stop that list on a child command error
or aggregate every child error into its return value.

### Current can point at an entry that is not playing

If the selected ID is already current while another ID is playing, a same-index
position write does not switch playback. The old activation then resumes the
wrong decoder entry. The helper conditionally clears only this stale current
pointer with `playlist-current-pos=-1`, which does not stop the playing entry,
and then performs the guarded position write.

If a competing client recreates the same split state before the position write,
the guarded numeric value is empty. mpv rejects the setter without changing
playback and the helper returns without resuming. The resulting expected mpv
numeric-parse diagnostic is not a Lua exception or an ignored test failure.

This special path has an explicit partial-state boundary: if the target moves
after clearing current, the rejected selection can leave current at `-1` while
the original playing ID and pause state remain intact. A native case asserts
that result. There is no claim of rollback across separate core operations.

### An empty drawn queue must not authorize a newly inserted row

Previously, `queue_selection_id == nil` bypassed the removed-selection check.
An insertion after drawing the empty panel but before observer delivery let
Enter start a row that had never been submitted to the overlay. Reconciliation
now requires a refresh first. A second deliberate Enter, or Enter after an
observer has already submitted the new selection, can activate the new ID.

Deletion follows the existing same rule: input before refresh rejects the
removed selection, while input after refresh can activate the new highlighted
row. A captured old mouse region continues to name its original ID. An observer
that rebuilds hit regions can legitimately replace the mapping for subsequent
input. Overlay submission alone is not evidence that a physical display has
presented the new pixels.

## Acceptance mechanisms

| Mechanism | Files | Evidence and limits |
| --- | --- | --- |
| Lua logic regression | `bridge/src/player/ui_test.lua` | Mock properties and input callbacks; native snapshots are copied, and guarded setters are evaluated against the mock core state. Includes invalid IDs and setter failures. Running this inside mpv does not make its playlist state native. |
| Real core with controlled callback order | `scripts/fixtures/player_queue_identity.lua`, `scripts/test_player_queue_identity.py` (`NativeCoreOrder`) | Actual mpv IDs, queue mutation, setter execution, decoder state, and start-file events. The wrapper schedules observer/input and lookup/write windows; canvas and pointer coordinates are synthetic. This is deterministic fault injection, not a measurement of naturally occurring desktop races. |
| Unwrapped private X11 | `scripts/test_player_queue_identity.py` (`QueueX11`) | Shipping Lua without the scheduling wrapper; real XTEST mouse clicks, mpv key input, and framebuffer selection acknowledgement on a private Xvfb. Covers repeated reordering, same-name replacement, clearing and rebuilding. It does not claim a particular stale-event interleaving. |
| Shipping entrypoints and existing X11 cases | Existing desktop-entry and `test_player_ui.py` gates | Both Music and Video routes and all three previously enumerated native interaction cases remain mandatory. |

The native cases cover observer-first and input-first removal, multiple
cross-page moves, stale moved/deleted mouse regions, same-name replacement,
lookup/write and selection/resume mutations, actual empty queues,
`playlist-clear` retaining playback, empty-to-insert Enter, current/playing
separation, and a playing entry with no current pointer.

The fixture requires actual native IDs to differ for duplicate occurrences and
replacement entries. Positive activation waits for the intended decoder ID;
negative activation checks current and pause against the explicitly expected
mutation result. Snapshots and events are saved alongside logs, with the UI
source hash, repository SHA when supplied by CI, and mpv version.

## Reproduction

Required tools: mpv with Lua support, Python 3, FFmpeg, Xvfb, libX11, libXtst,
and the existing desktop-entry prerequisites. Missing tools and unavailable
private-display sockets fail the acceptance; no test is silently skipped.

```sh
mpv --version
timeout 20s mpv --no-config --vo=null --ao=null --idle=yes \
  --script=bridge/src/player/ui_test.lua

JWM_QUEUE_EVIDENCE_DIR=target/queue-evidence \
  python3 scripts/test_player_queue_identity.py -v NativeCoreOrder
JWM_QUEUE_EVIDENCE_DIR=target/queue-evidence \
  python3 scripts/test_player_queue_identity.py -v QueueX11

python3 scripts/test_player_ui.py -v \
  PlayerUI.test_choose_audio_tracks_without_replacing_playback \
  PlayerUI.test_queue_keyboard_focus_and_endpoints_do_not_start_playback \
  PlayerUI.test_queue_subtitles_mouse_keyboard_and_decoder_fallback

cargo build --manifest-path bridge/Cargo.toml --locked \
  --bin jwm-player --target-dir target/player-desktop
python3 scripts/test-player-desktop-entrypoints.py \
  target/player-desktop/debug/jwm-player
```

For a test-only negative control, extract the audited unmodified source and
run the same native tests against it. Failures here are expected:

```sh
mkdir -p target/queue-baseline
git show f1758fd2173d4d38f20beec2b265e984a6a98305:bridge/src/player/ui.lua \
  > target/queue-baseline/ui.lua
JWM_QUEUE_UI_SOURCE="$PWD/target/queue-baseline/ui.lua" \
JWM_QUEUE_EVIDENCE_DIR=target/queue-baseline/evidence \
  python3 scripts/test_player_queue_identity.py -v NativeCoreOrder
```

During this audit, the real local mpv 0.40.0 negative control reproduced wrong
ID activation after lookup/reordering (target ID 2, wrong current ID 3),
same-name replacement activation (new ID 13), unpause after clearing, the unseen
empty-to-insert activation, and the current/playing split. These are actual
controlled-core results, separate from the successful historical mpv 0.37.0
X11 run. The local sandbox rejected Unix sockets, so its X11 attempt supplies
no X11 success evidence; the workflow is the required execution surface.

## CI and scope

`Player desktop entrypoints (private X11)` now executes the logic, native-core,
and unwrapped-X11 tests before the existing shipping-entrypoint acceptance.
It uploads `player-queue-identity-<github.sha>` on success or failure. Read the
run conclusion, individual test output, source hash, native snapshots and event
IDs together; a queued run or uploaded artifact alone is not a passing result.

The change does not serialize arbitrary third-party IPC clients. In particular,
a client can explicitly start a different file and independently point current
back at the intended ID between separate operations. Proving decoder identity
through every such external playback override would require an asynchronous
pending-activation protocol and another acceptance scope. The tests here prove
the enumerated queue edits and observer/input orderings; they do not establish
physical hardware, Wayland, or arbitrary external-client race coverage.
