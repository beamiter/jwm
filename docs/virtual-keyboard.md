# Wayland virtual-keyboard migration

JWM uses Smithay's virtual-keyboard input-device API and keeps virtual and
physical keyboard state independent. Input methods can send text directly
to the focused text field and display a separate candidate window.

## Event paths

| Source | Path | Policy |
| --- | --- | --- |
| Physical keyboard | udev / X11-nested / winit → existing lock/layer/modal/shortcut filter → Smithay keyboard → IME grab or focused client | Unchanged |
| Virtual keyboard | zwp_virtual_keyboard_v1 → Smithay device event → JwmWaylandState callback → compatibility delivery → focused wl_keyboard | Per-device map/modifiers; no IME re-entry or WM shortcut emission |
| IME composition | text-input-v3 enable/commit → input-method-v2 preedit/commit_string/commit → active text input | Unchanged; covered by wire tests |
| Focus | SeatHandler::focus_changed → invalidate accepted virtual key presses → normal data-device focus | Prevents old releases after A→B→A |
| Session lock | session_locked + lock epoch → drop virtual keys/modifiers, clear transient device state | Physical input continues through the existing locker route |
| JWM modal UI | virtual_input_blocked (lock card, shell panels, screenshot/long-screenshot capture, inactive session) → release held keys to their target, drop the rest | Focus does not move, so held keys are released explicitly |
| Monitor-lock shade | focused window shown only behind shades → same as modal UI | Follows keyboard focus, not the pointer |

The upstream commits are `7454d68a`, `553eaf9d`, and `9786228e`. Their source
changes are backported together. Upstream's example installs a virtual keymap
into the physical seat and explicitly does not restore it; that example is not
suitable for JWM's compatibility requirements.

The local Smithay `forward_virtual_keyboard` bridge retains the old independent
virtual XKB state. It uses Smithay's keymap cache and focused wl_keyboard
selection. The bridge does not modify physical pressed keys, modifier locks,
keymap, LEDs or IME grab state. This also avoids feeding IME-forwarded keys
back into that IME, without trying to infer IME identity from popup creation.

Virtual input does **not** gain new global-shortcut behavior in this change.
Standalone virtual keyboards retain the old pass-through policy. Generalizing
those devices to the physical shortcut pipeline needs a separate source-aware
policy change and desktop validation. The new upstream APIs are available for
that future step. Virtual key presses do not become trusted popup/activation
serials, nor do they enter the WM backend-event queue.

Destroy/disconnect releases only accepted keys still belonging to the same
focus and lock generation. No release is sent to a newly focused client.
No-keymap devices follow configured seat keymap reloads. Modifier masks can be
stored while no client is focused but are never applied to physical XKB state.
All virtual input is blocked during a session lock, including virtual input
into the locker; enabling an on-screen keyboard for a locker would require an
explicit authenticated policy, outside this change. JWM's own lock card, its
shell panels and interactive captures block virtual input the same way while
they keep physical keys from clients; keyboard focus stays on the app then, so
a key held when the block began is released to that app instead of repeating.
A monitor-lock shade blocks virtual input only for a focused window shown
behind it: typing continues on the unlocked monitor wherever the pointer rests.
Keymaps are read with a bounded `pread`, never memory-mapped, so a size larger
than the client's file cannot crash the compositor.

## Reproducible automated checks

On a Linux machine with the repository's CI build dependencies:

```sh
scripts/test.sh --lib --no-default-features --features backend-wayland-nested virtual_keyboard_regressions
scripts/test.sh --lib --bins --tests --no-default-features --features backend-wayland-nested
EGL_PLATFORM=surfaceless JWM_REQUIRE_HEADLESS_GL=1 scripts/test.sh
cargo check --locked --all-targets
cargo clippy --locked --lib --bins --tests --no-deps -- -D warnings
cargo fmt --all -- --check
```

The socket tests use the production `JwmWaylandState`, real registry binds,
SCM_RIGHTS keymaps, virtual-keyboard requests, keyboard events, input-method
keyboard grabs and text-input-v3 requests. They cover UTF-8 composition,
candidate routing, touch coordinates and popup destruction during a press.
Testing a dictionary and its selection keys requires a running input method.

## Candidate windows

For input-method-v2, JWM positions the candidate surface tree at the text
cursor, flips it above the line when there is too little space below and
keeps it inside the parent where possible. A scaled buffer or a child with
a negative offset can change the bounds. The candidate becomes interactive
on each output after frame submission. A wheel event or click can reach a
candidate that just appeared under a stationary pointer. The text field
keeps keyboard focus. If the input method destroys the window on press,
the matching release stays out of the text field.

In a virtual DRM/KMS session with Fcitx 5.1.7 and Pinyin, the same
text-input-v3 field received `你好` three times, selected by Space, a click
and a number key. In the same fixture the classic UI in Fcitx 5.0.14 could
stop requesting a new input popup after dismissing the first one on that
input context. When diagnosing a missing second popup, check for a new
`get_input_popup_surface` request as well as the committed buffer. See the
[Ubuntu 22.04 Fcitx workaround](../packaging/fcitx5-jammy/README.md) for
the affected Classic UI release.

## Real desktop gate (not completed in the build environment)

Record JWM commit, backend, fcitx5 version/addons, keyboard layouts, toolkit
versions and pass/fail evidence. Use a disposable nested session first, then
DRM/KMS. Do not replace a working desktop until this gate passes.

| Scenario | Required observation |
| --- | --- |
| GTK and Qt Wayland text fields; browser and terminal | Type `nihao`, see composition/candidates, confirm `你好` exactly once with the input method’s configured candidate selection key |
| Chinese/English toggle, punctuation, Backspace, Escape | No missing/duplicate keys; cancellation and punctuation are correct |
| Unhandled fcitx keys | Reach the app once; no CPU spin or keyboard-grab loop |
| Physical Shift/Ctrl/Alt held while enabling/disabling IME | No stuck or lost modifier; CapsLock/NumLock survive focus and IME destruction |
| Two windows, pointer focus, Alt+Tab, tag switch, popup | Composition follows/deactivates on focus correctly; old releases do not reach the new window |
| Configured global shortcuts and shortcut-inhibited app | Physical bindings retain their prior behavior; virtual pass-through does not add bindings |
| Different virtual and physical keymaps; reload layout | First subsequent physical key uses the configured physical map |
| Lock before/during composition; unlock; kill/restart fcitx | No app input while locked, no virtual locker input, no replay after unlock; physical locker input works |
| Candidate popup and click selection | Correct position and selected text under multi-output scale changes |

### Terminal, launcher and Files sequence

Run this sequence in the same session with a Wayland terminal, JWM Files and
fcitx5 Pinyin. Leave the terminal and Files visible on the same tag. Prepare a
Files search with two identifiable results and a terminal text editor showing
the insertion point.

| Step | Expected observation |
| --- | --- |
| In the terminal editor, type `nihao` and select `你好` from the candidates. Repeat with Space and a candidate number in separate attempts. Test Enter separately against the active input method’s configuration. | Each selected candidate reaches the editor once. The keys have no window or launcher side effect. |
| Open the launcher with Alt+R, then dismiss it with Esc. Type another Pinyin phrase. | The same editor and insertion point receive the next composition without a click. |
| Switch to Files. With the Files filename search entry focused, press Escape during active Pinyin, then compose again and select a candidate with Space or a number. Test the configured behavior of Enter separately. | Escape clears preedit without closing the panel. Candidate keys stay with the input method. Committing a candidate leaves the text in the entry without opening, searching for or previewing a result. |
| Submit the query after composition, focus a result, press Space to preview and Esc to close the preview. Move the pointer over a different result without clicking. | The preview closes onto the original result. The keyboard target, query and scroll position can be checked before and after. |
| Alt+Tab back to the terminal and compose again. With a second physical output, repeat after moving focus to that output and back. | The intended terminal editor receives the next composition. The candidate popup follows the focused editor on the active output. |

Fcitx5 Pinyin can use Return to commit raw Latin Pinyin during composition;
do not count that as selecting the Chinese candidate. The isolated Files native
fixture uses digit 1 or Space for candidate selection, and sends a distinct
Return only after the Chinese text is committed.

Record the focused window and control, candidate key, committed text and any
unexpected action for each step. Use the `ime` case in the
[daily-drive evidence gate](daily-drive.md#run-the-daily-drive-acceptance-gate).
A single-output run can cover the first sequence. Record the two-output
observation only when both outputs were present during the run.

## Rollback

Keep the upstream backport, compositor adapter, tests and this documentation in
one atomic commit. Revert that commit and rebuild to recover the previous
virtual-keyboard implementation. No configuration or saved-state migration is
required. Do not revert only the compositor adapter: the upstream API requires
its callback implementation.
